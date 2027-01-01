# Changelog

## 0.32.8

- `computerRead`, `computerWatch` and `computerNotes` read the computer's parts, health, resources and updates in one answer, and the notes of one update. They need CortexKit 0.25.80.

## 0.32.7

- `call` can reopen a route and resend once when the daemon's proof that a request was not sent arrives just after the route's `GOODBYE`.

## 0.32.6

- On Windows Server over Remote Desktop, `discoverConnectionFile` finds the running service, too. Such a session has a temporary folder of its own, and the service has its file in the one above.

## 0.32.5

- `ConfigLeftOut.value`: what the person's own settings file has in a line that this version of the module doesn't know. Services from 0.25.70 on send it.

## 0.32.4

- On Windows, `discoverConnectionFile` finds the local service also when `%TEMP%` has a short name in it, as Windows sets it for a user folder that is longer than eight characters or has a space.

## 0.32.3

- Add `discoverConnectionFile` with typed discovery errors. `SubcClient.connect({})` can now find the local service without a connection-file path.

## 0.32.2

- A restore's status has `backup_made_at_ms`, the time of the backup that comes back.

## 0.32.1

- `@cortexkit/subc-client/consumer` is an entry for programs that only call the service. It leaves out `SubcProvider` and
  the native helper, which put about 7 MB into every bundle.
- `confirmOperator` and `confirmOperatorReview` take the question also as a phrase, for the person's language.
- `findProvider` answers `not_offered` although a module that never said what it offers has failed or was stopped. It answered `unknown` as long as that module stood still.
- Add typed restore operations and whole restore status snapshots on channel zero.

## 0.32.0

- `findProvider` answers `{ status: "older_service" }` when an older service can't list modules that don't run. It
  answered `unknown` there, as for a service that will know in a moment. A `switch` over the status needs the new case.

## 0.31.1

- Provider health callbacks can return `causes` alongside `summary` so readers can translate what went wrong.

## 0.31.0

- `findProvider` tells an installed provider that restarts, was stopped or failed (`away`)
  from one that nobody has here (`not_offered`), and says `unknown` while the service
  can't tell. `resolveProvider` answers `capability_unprovided` to all three.
- `restartSelf` now lists `os_permission_granted` as a reason to ask for a new process after a person grants an OS permission.
- A module whose request for its settings gets no answer in time asks again,
  after 5 seconds at first and after a minute at most, until the service
  answers. Before, a module that started while the computer was busy could wait
  for its first settings until somebody changed one.
- A module with 64 requests open still answers its health check. Until now
  CortexKit could restart such a module in the middle of its work.
- `onBind`, `onBound` and `onRouteGone` can wait for a request on their own
  provider, such as a settings read, and a slow one no longer holds up other
  routes, cancellations or health checks. They keep their order for each route
  channel, but callbacks of different routes can now overlap. A route's requests
  start once its `onBound` has finished, now also with `liveUpgrade`.
- A provider's question reaches the handlers of the call it belongs to. Managed
  calls share a route only when they carry the same `ReverseRequestRegistry`, so
  keep one registry for the calls that belong together and close its route with
  `closeManagedRoute` when you're done with it. Calls without handlers share a
  route as before.
- A call's `timeoutMs` also covers the time to open its route, for the first send
  and for the resend after a refusal. Until now the request could get that time
  back and end later than the caller had asked for.
- A subscription whose request is too large to send ends at once, and `ended`
  says so with kind `error` and code `frame_body_too_large`. Until now `ended`
  could stay open forever or report a lost connection.
- `resolveProvider` and `resolveProviders` ask the service only for the modules
  with that capability, not for the whole list of modules. Older services still
  send it.
- When a module stops waiting for an answer from you, its question goes away
  instead of staying on the screen. For developers: a provider's `request` sends a
  `Cancel` when its time is over, and handlers of `ReverseRequestRegistry` get
  `signal`, which aborts when the module takes its question back or the route ends.
- Setting the computer's clock no longer ends a healthy connection at the moment
  a call runs into its time limit.
- A call whose time runs out while its content is being prepared is no longer
  sent. It ends with kind `not_sent` and can be repeated.
- The same now holds for the last step before sending, which takes time when a
  body is large. This also applies to `request`. Before, the call got that time
  back and could still be carried out after its `timeoutMs`.
- `onRouteGone` is also called for the routes of a connection that is lost, before
  or while the provider connects again. Before, what `onBound` had set up for such
  a route could go on running after every lost connection.
- A cancelled request is answered at once, even while its route is still being set
  up or 64 other requests are running, and nothing of it stays in memory.
- Routes that CortexKit has given up in the meantime no longer hold up new ones in
  a busy module. Their `onBind` isn't called any more.
- `onRouteGone` waits until the route's `onBind` has finished, now also when
  CortexKit is updated in the middle of it.
- Confirm with shared JSON test fixtures generated by the Rust protocol crate that providers accept `route.bind` carrying `call_mode` and scoped `expires_at_ms`. The provider ignores these fields and does not expose them in `RouteBindRequest`; this confirms decoding tolerance, not call-mode enforcement.
- This package has no `scope.describe` API or reply decoder, so adding `expires_at_ms` to describe replies requires no TypeScript reader migration. No scope API or optional response fields were added.

## 0.30.4

- Add `SubcProvider.configEditNote(note)` for the Agent Foundational Toolkit: it tells the service
  which agent changed a settings file, so that the person who approves the change
  sees the name. `false` means that the service doesn't watch the file, or that
  the note changes nothing. An older service gives `not_supported`.

## 0.30.3

- When CortexKit restarts, a tool call that hasn't been sent can now wait up to
  a minute for the service to return. A shorter call deadline or cancellation
  still ends that call's wait without stopping other calls. Calls already sent
  are not repeated after a dropped connection.
- If CortexKit still doesn't answer, the error says the call wasn't sent. Try
  again once later, or run `ck doctor` if CortexKit still doesn't answer.

## 0.30.2

- A managed call no longer fails because another call had a shorter `timeoutMs`.
  When two calls wait for the same route, for example while a module restarts,
  and the first one's time runs out, the other goes on for its own time. A
  refusal that can't be retried still ends both.
- After CortexKit restarts, a session has one route to a module again. Until now
  a second one could stay open, which `closeManagedRoute` didn't close.
- A dead connection is also noticed when a `route.open` gets no answer in time,
  and also while the next call is already waiting. That call then runs on a new
  connection, where before each call waited out its whole time. A module that is
  only slow doesn't cost the connection. An open `catalogWatch`, or another
  session that waits for its route, doesn't keep a dead connection alive.
- A call with a short `timeoutMs` no longer closes the connection when its time
  runs out before its route could be asked for, so other sessions' running calls
  go on. It ends with kind `not_sent` and code `request_deadline`, and can be
  repeated.

## 0.30.1

- `ConfigView` has the optional members `left_out` and `more_left_out`: pieces of
  a project's settings file that this computer doesn't use, each a
  `ConfigLeftOut` with path, code and a finished sentence. When one of them is
  present, the project layer's `bytes` and `digest` are those of the rest of the
  file, and not of the file on disk.
- Add `SubcProvider.restartSelf(reason)`. A module whose settings declaration
  changed while it runs, for example because a person installed an add-on
  package, asks the daemon for a planned restart with `declaration_changed`.
  `true` means that it is scheduled, `false` that the daemon is too old. Don't
  use it to get rid of a fault: exit instead, so that the daemon counts it.
- `confirmOperator` and `confirmOperatorReview` wait 295 seconds instead of 290,
  so that the service's answer that nobody answered arrives before they give up.
- The manifest accepts `hooks`: what the module does in chats, for the person to
  allow before anything happens. `connect()` refuses a wrong shape with code
  `invalid_manifest` and says which entry is wrong.
- `CatalogEntry.hooks` is what a module declared. Read it with the new
  `readCatalogHooks(entry)`, which returns `undeclared`, `declared` with the
  entries, or `malformed` with the reason.
- `ConfigPlanView` has the optional members `settings_first_changed_ms` and `settings_last_changed_ms`: when the service saw the first and the last change that `settings_file_change` names.

## 0.30.0

- A module written with `SubcProvider` can be a full tool provider. Declare
  `capabilities: { provides: ["tool-provider/v1"] }` in the manifest so that
  other modules find it; `connect()` rejects an unknown member or a bad name with
  code `invalid_manifest` before it connects. `onBind` now receives `scope` (which
  agent calls, and whether its session is a head or a worker) and
  `role_versions`. `scope` is absent when the daemon attests none, and a bind with
  a malformed one is refused with `invalid_request`. The README has an example.
- `onBind` also receives `call_mode`, `admission_facts`, `observed_peer`,
  `operator_app` and `peer_build`. The manifest accepts `display_name`, `events`,
  `self_signals`, `flow_operations`, `operation_deferral`, `confirm_operations`,
  `routine_operations`, `provider_declarations` and a `description` on management
  operations; until now they were dropped before HELLO.
- `DaemonUnavailableError` says "The CortexKit service is not running" instead
  of "CortexKit's daemon". Its `code`, `recovery` and class are the same.

## 0.29.6

- Add `SubcClient.catalogSnapshot(moduleId?)`, which returns the module list
  together with its `generation` and `catalog_complete`. For a module that isn't
  listed, `true` means that it isn't set up on this computer, `false` that the
  service is still adding or removing modules, so ask again after the next
  `catalogWatch` event, and `undefined` that an older service doesn't say.
  `catalogList` is unchanged.

## 0.29.5

- Add operator review confirmation and review readiness to `SubcProvider`.
  Reviews require support on the current connection and a bound confirmation
  reply. The SDK never retries a review as a summary-only confirmation.

## 0.29.4

- Accept fleet settings snapshots in `config.get` and `config.review`. A fleet layer has neither a file path nor a proposal ID, and the reader refused it as an invalid layer. Every other layer still needs exactly one of the two.

## 0.29.3

- Read optional `CatalogEntry.configured_enabled` to distinguish settings-disabled modules from runtime stops. Older daemons and rows without a configured entry leave it absent.

## 0.29.2

- Expose the declaration receipt's saved settings diagnostics on `ModuleConfig`.

## 0.29.1

- Read optional `CatalogEntry.state` without discarding unknown values. Use
  `isCatalogEntryRunning(entry)` to distinguish running modules from other
  installed modules. Older daemons omit `state` and list only connected modules.
- `resolveProvider` and `resolveProviders` only consider running catalog entries
  when resolving a capability.

## 0.29.0

- Add `SubcClient.callTool(moduleId, name, args, opts)` for tool-provider
  routes. It sends the `ToolCallRequest` body (`{ name, arguments }` plus only
  the optional members the caller supplies: `tool_call_id`, `progress_token`,
  `call_key`, `schema_pin`, `preset`, `origin`, `output_refs`) on a managed
  `tool_provider` route, returns the provider's reply like `call()` does, and
  shares its retry and eviction behaviour. `call()` with
  `targetKind: "tool_provider"` (per call or as the client default) now
  refuses locally with code `tool_provider_requires_call_tool` instead of
  sending a method envelope the provider cannot decode (issue #162).

- Recognize the module-only `daemon_shutdown` reason as terminal without
  advertising it to the daemon as a client route close reason.

- Retry `route.open` when the daemon cannot finish checking a desktop build.
  An untrusted desktop build is a terminal refusal on that connection.

- Declare a module's own name with `managementSurfaceManifest` (`moduleName`)
  and read the original name on `CatalogEntry` (`module_name`).

- Declare a module's Lucide icon name with `managementSurfaceManifest` and
  read it on `CatalogEntry`.

- Declare management operation titles, groups, and dependencies with
  `managementSurfaceManifest` and read the maps on `CatalogEntry`.

- `ConfigFileError` includes an optional `pointer` for the setting at fault.
- `HealthReport` gains optional `summary`, one plain sentence for a person,
  sent beside `detail` in the `health.check` reply and omitted when undefined.
- Send optional `hosts_third_party_code` in HELLO and expose effective
  declarations and their digest in the catalog and the digest on spawn targets.

## 0.28.0

- Use `error.isRouteDead()` on `SubcError` and `SubcCallError`, and
  `isRouteDead(end)` on subscription ends, instead of passing absent flags to
  `isEstablishedRouteDead`. The client classifies established-route Error
  frames using their envelope flags. Subscription ends now use `route_dead`
  instead of `error` for that case, with the same code, message and detail.
  Automatic eviction and retry are unchanged.

## 0.27.3

- Add a per-notice `accepting` argument to the module-side `onDraining` hook and `SubcProvider.drainReady()` to signal that a negotiated accepting drain can finish.

## 0.27.2

- Fall back to a normal restart on daemon upgrade when an older SDK copy
  created the process-wide registration owner, which then lacks the methods a
  resume needs. The provider logs the reason once per process and continues to
  register normally.

## 0.27.1

- Export `ConfigPlanView`, including the store's stamp state at plan creation
  when stated by the daemon.

## 0.27.0

- Supervised providers on Linux and macOS can opt into in-place daemon upgrades
  with `liveUpgrade`. The provider resumes over the local endpoint, queues
  optional `resumeScopeSync` before other traffic, and reports the result to
  `onReconnected` while configuration delivery runs. New calls fenced by an
  upgrade fail with `not_sent` / `daemon_upgrade`; old route handles do not resume.
- Check live-upgrade message bytes against the Rust fixtures. The published
  0.26.8 decoder accepts a HELLO_ACK with an extra `resume_token`, so daemons can
  ship token support before providers opt in. Credentials stay private to the SDK.

## 0.26.12

- Export types for pending settings card status, the display-only grouping
  of files on a daemon-filed plan, and `config.revert` request and reply bodies.

## 0.26.11

- Add `ModuleConfigOptions.onProjectError` to report which project's refresh
  failed. If omitted, errors still reach `onError`.

## 0.26.10

- Stop retrying route opens when the daemon returns boolean `detail.expected_back: false`.
  Export `isRetryableRouteOpenRefusal` for consumers with their own retry loop.

## 0.26.9

- Export wire types for settings file errors in `config.watch` and
  `config.status`, including optional project/workspace `layer` and `path`.

## 0.26.8

- `BindIdentity.project_root` is optional. Omit it to open a route without a project root.

## 0.26.7

- Add project refreshes to `ModuleConfig`, with per-project state and delivery report retries.

## 0.26.6

- Accept federated `app` peers and optional origin principals, stable peer machine
  ids, portable project/root identity pairs, run ids and flow owner agent ids with strict validation. Readers ship first:
  senders must not emit these until every receiver they reach runs protocol 0.37.4.
- Add typed `root_key` attribution to scope record inputs, distinguishing
  repository remotes from operator labels. Upgrade daemons before sending records
  with this member. The SDK's generic management replies remain unchanged.

## 0.26.5

- Expose pending declaration metadata while applying and acknowledging the
  daemon-provided last approved settings.

## 0.26.4

- Exit successfully after a daemon GOODBYE on an inherited registration
  connection. Unexpected connection loss still exits with a failure status so
  the supervisor restarts the module, and local close still returns normally.

## 0.26.3

- Register additional providers under a supervised owner's reserved prefix with
  exact-id prefix claims minted on the owner's channel and presented before
  HELLO, without a launch nonce. Prefix children remain brokered and never take
  the inherited channel or become claim brokers.
- Wait for the owner's registration within the connect budget when an extra
  provider starts first. Only `claim_prefix_refused` permits plain TCP fallback;
  other mint failures report the provider id and refusal code.
- Restore the owner's launch nonce in extra providers' HELLOs for legacy launches
  without an adopted registration channel. Keep the launched process's
  no-reconnect default and the single inherited-channel owner.

## 0.26.2

- Reserve the inherited registration channel and launch nonce for the launched
  module id. Other providers in the same process register over the connection
  file in any order. A second provider for the launched id reports
  `registration_already_taken` with the module id in its message.
- Keep the no-reconnect default for every provider in a launched process,
  including other module ids registering without inherited credentials.
  Other ids may still opt in with `reconnectOnDrop: true`.

## 0.26.1

- Managed calls whose `route.open` control request times out locally now fail
  `not_sent`, even when an injected retry clock has not reached the deadline.
  Preserve the last daemon refusal code when present, otherwise report
  `request_deadline`. The call's data request is never sent while opening a route.

## 0.26.0

- Use the script runner's provided `ck:registration` helper when available, while
  retaining the package-local native helper for ordinary Node and Bun launches.
- Add the `ck-script-runner` export condition for single-file bundles without
  native addon fallbacks. Bundle with `--conditions=ck-script-runner` for the runner.

## 0.25.0

- Compiled Bun modules now embed the platform's native registration helper and
  adopt the daemon's private channel automatically. A named channel whose helper
  cannot load fails with `ClaimError` code `registration_helper_unavailable`,
  retaining the load error in the message and `cause` instead of silently using
  launch-secret registration. A loaded helper's not-supervised decision remains
  nonfatal for inherited metadata in child processes.
- A managed call whose last route.open attempt times out at the retry
  deadline now fails `not_sent` with the refusal that used up the deadline
  (for example `module_reloading`), instead of a terminal local timeout.
- The npm package now carries all six native registration helpers (Linux,
  macOS and Windows, each x64 and arm64). PR and train builds check the same
  assembled bundle as tag releases before publishing is allowed.
- **TypeScript migration:** exported `KnownRouteCloseReason` adds
  `authority_changed`. Update exhaustive switches or records for the new
  member; it is reopenable. Unknown reasons remain conservatively classified.
- Add opt-in provider `config` hooks for declaration, immutable review, apply,
  ACK/NACK and changed hints. Rate-limit retries of application reports while
  the daemon finishes securing the approved generation. Adoption begins only when
  serving. Refusals retain the last view, and a first refusal exposes typed
  `no_approved_config` availability without file bytes. Only daemons lacking
  `config.gate` permit the legacy file reader. The sample handles absent and
  unchanged fields under a closed schema.
- Add private inherited child registration and explicit helper/provider claims.
  Upgrade supervised providers and declare registration-channel support before
  stamping; stamped script entry points are refused. Release packaging now
  requires all six native registration builds and checks their presence before
  publishing. Ordinary consumer clients need no native registration channel.
- Add optional caller/target authority metadata, catalog watches and negotiated
  close reasons. Discovery metadata is not authorization evidence; unsafe
  authority integers are rejected and unknown origins remain unmarked.
- The gate ships with the stamp off and unstamped installs behave as before.
  Stamped delivery comes from the approved store, not edited files. Rollback
  restores retained configuration inputs while the daemon rechecks and
  re-reviews changed programs; an approval is not a completed delivery.

## 0.24.5

- When a request's deadline passes while the computer is asleep, wait up to
  15 more seconds for its reply after waking instead of immediately reporting a
  timeout. The original call can still finish normally, without sending the
  command again. This grace is granted at most once per request when the wall
  clock advances more than the awake clock; on platforms where both clocks count
  sleep, deadlines are unchanged. Set `sleepGraceMs` on the client or an individual
  request to change the window, or to `0` to disable it. Subscriptions are unchanged.

## 0.24.4

- Expose optional CatalogEntry.operation_deferral metadata mirrored from provider manifests.

## 0.24.3

- Add optional display-only `agent_name` and `flow_name` remote-claim input fields. Omit invalid names without refusing the claim: the same 1–80 Unicode scalar plain-text rule as `peer_name`, excluding controls and bidi formatting. Names never identify a caller. Generic management replies remain unmodified; the daemon validates names before serving them.

## 0.24.2

- Reject non-object non-null `remote_claim` inputs rather than silently dropping falsy values. Null and undefined both omit the claim, matching Rust. Shared Rust/TypeScript request fixtures cover all claim kinds and absence.

- Add federated scope input types and strict nested request serialization, matched to Rust golden fixtures. Unknown scope-kind strings remain representable; the provider still ignores stamp fields it does not model. Treat `target_federated_unsupported` as a terminal route-open refusal.

## 0.24.1

- Expose optional `CatalogEntry.display_name` from module manifests. Apps fall back to `module_id` when absent; older catalog replies remain compatible.

## 0.24.0

- Bound local admission by the request deadline, refusing to write with less
  than 1 ms left. Serial subscriptions retain FIFO order with ordinary calls.
  Legacy write failures preserve their original error classes, and a managed
  route closed during its open leaves no admission gate behind.
- Opt in to route credit refusals. Negotiated routes use FIFO request and watch
  windows, retaining slots until a wire terminal or route close, and retry only
  daemon-origin `route_busy` refusals without invalidating the route. Older
  daemons keep their existing behaviour.

## 0.23.2

- Add optional `CatalogEntry.provenance`, reusing `ManifestProvenance` to describe the registered module's declared build. Catalog decoding is unchanged and accepts entries without provenance.

## 0.23.1

- `bind_busy` is a retryable route-open refusal, matching subc-protocol
  0.34.3: the target module's state for that route is temporarily in use, and
  nothing was sent on the route. Managed calls retry it like the other
  retryable route-open refusals. A direct `routeOpen()` doesn't retry: its
  promise rejects with a `SubcError` carrying the code and detail.
- A provider's `onBind` rejection can carry a `detail` object, sent as the
  error's `detail`. The daemon relays the code, message and detail to the
  opener. Omitting it keeps the error
  body's bytes unchanged.

## 0.23.0

- Registered providers can own session scopes with `scopeSync` and `scopeApply`.
  Owners can attach a working directory and name the modules allowed to carry
  the scope. Replies preserve per-record refusals and explicit end results;
  whole-call refusals use `SubcProviderError` with the daemon's code.
- Export the scope record, attribution, parent, carrier, end and reply types.
  Scope requests follow the Rust client's field names and default omissions.

## 0.22.12

- `isRetryableRouteOpenCode` treats `session_address_unavailable` as
  retryable, matching subc-protocol 0.34.1. A target module answers it from
  its own bind while it can't yet resolve a session's state.

## 0.22.11

- Add `transport: "local"` to consumer connect options. TCP remains the default with unchanged bytes. Local mode re-reads the owner-checked connection file on every initial and reconnect attempt and connects only to its current Unix socket or Windows pipe. Missing metadata gives `local_endpoint_absent`; local connect errors retain their cause and never fall back to TCP. Export `LocalEndpoint` and `readConnectionFileWithLocalEndpoint` for endpoint-aware readers without changing the legacy reader's behavior.
- Connection failures continue to use the existing string-valued `SubcError.code` and `SubcCallError.code` fields, including `local_endpoint_absent` for missing local metadata. The frame decoder's `DecodeErrorCode` union is unchanged.

## 0.22.10

- Add optional opaque `role_declarations` objects to provider manifests and catalog entries. HELLO normalization preserves nonempty declarations without interpreting role-owned schemas and omits absent or empty maps, preserving legacy bytes. Older daemons silently drop the manifest field.

## 0.22.9

- Add optional `rich_ui` metadata to provider manifests and catalog entries, and the optional `nonce_verified` catalog fact. Both fields are additive and absent from legacy HELLO/catalog bytes; TypeScript catalog decoding remains permissive.

## 0.22.8

- Mark every held subscription request with `SUBSCRIPTION_FLAG` so module drains exclude it from their quiescence wait; ordinary calls remain unmarked.

## 0.22.7

- Export `MAX_DELIVERED_FRAME_LEN` (4,194,304 bytes, header included), mirroring subc-protocol 0.32.9: the largest frame the daemon delivers from a module to a client. A module should keep each reply, stream frame, error, reverse request and push within it; a larger one is never forwarded. The golden conformance test checks it against the Rust fixture.

## 0.22.6

- Managed `call()` / `callBinary()` now resend once after a data-plane ERROR `module_reloading`, matching subc-client-rs 0.30.3. The daemon answers a request on an established route with that code only while the module drains for a restart, reload or disable, and before forwarding it, so the module never received the request. The call evicts the cached route, reopens it (waiting out the drain's `route.open` refusals until the replacement registers) and resends. The resend shares the single resend budget with `unknown_channel` and `stale_route_epoch`, so a second refusal is thrown; it is skipped when the call's `signal` is already aborted, and when the call has a `timeoutMs` it uses only the time left of it. `isEstablishedRouteDead` is unchanged.

## 0.22.5

- Add optional `operation_delivery` maps to `ManifestInput` and `CatalogEntry`. HELLO normalization preserves open delivery strings and omits absent or empty maps. Only `"watch"` on a declared management query is subscribable; unknown strings are metadata, not watch permission. Catalog discovery requires a daemon that projects the field; older daemons drop it.

## 0.22.4

- A read with an absolute deadline now fails at that deadline even while the peer keeps sending bytes. Previously a byte arriving just after the deadline timer fired cancelled the pending timeout check, so a slowly dripping peer could hold the read open long past its deadline (seen on Windows: 616 ms against a 60 ms deadline). Reads with an idle budget still extend on progress.

## 0.22.3

- Export `DaemonUnavailableError`, a `SubcCallError` with `kind: "not_sent"` and `recovery: "user_action_required"`, for initial missing-file/refused-port failures and exhausted transient transport reconnects. It explains that the daemon is not running or unreachable and asks hosts to stop CortexKit tool calls until the user runs `ck setup` or restarts the service and confirms recovery. The original `cause` and its `code` are retained. Reconnect budgets, authentication/validation errors and already-sent unknown-outcome failures are unchanged.

## 0.22.2

- Add `Subscription.ended: Promise<SubscriptionEnd>`, which always resolves with the first terminal outcome: Response bytes (including an empty body), STREAM_END, module ERROR code/message/detail, route close reason, connection loss or caller unsubscribe. `closed: Promise<void>` retains its existing resolve/reject behavior.

## 0.22.1

- Pin `scope_epoch_in_use` as terminal alongside scope bind-proof refusals in the shared decision table.

## 0.22.0

- Add `RouteScope.bindProof`, sent as `bind_proof`: the secret a scope's owner gave the host that registered the session. When the owner registered a hash of that secret with the scope, the daemon admits a route under the scope only with the matching proof. The two refusals (`scope_bind_proof_required`, `scope_bind_proof_mismatch`) are terminal (`crates/subc-protocol/tests/golden/decision_tables.json`) and are never retried. Route cache keys tell different proofs apart. A scope registered without a hash ignores the proof, so a host holding one can always send it.

## 0.21.4

- Add cached `launchNonceAsync()` and `launchNonceOrUndefinedAsync()` readers. The SDK uses them to supply the nonce in its module-registration message and in `route.open` consumer identities. Windows reads retry busy pipe instances for at most 500 ms and wait at most two seconds for all bytes and EOF; the module reports `pipe` in `manifest.provenance.launch_nonce_source` when registering. Unix descriptor behavior remains unchanged.
- When the daemon sets `SUBC_LAUNCH_NONCE_PIPE_FALLBACK=env`, async readers prefer the pipe but cache `SUBC_LAUNCH_NONCE` and its `env` source if delivery fails or returns an incomplete secret. Sync readers may cache that explicitly permitted copy before async initialization; whichever result is cached first remains stable. The daemon keeps the environment copy until every module reads the pipe.
- Without `SUBC_LAUNCH_NONCE_PIPE_FALLBACK=env`, failed Windows pipe reads remain errors even when the environment copy exists, and sync reads throw `PipeNeedsAsync` before async initialization. Unix descriptor behavior is unchanged. Remove the permission with the environment copy once every module reads the pipe; allowing the copy does not isolate processes running as the same user or let Node restrict server impersonation.
- Node's `net.connect` does not request the Windows flags that would let a pipe server inspect the client's identity without impersonating its token. A counterfeit server could therefore act with the module's same-user token. Before starting the module, the daemon creates the only pipe instance with that name; the name cannot be reused while its handle stays open. The current user's client rights allow reading, waiting and the handle-attribute changes libuv needs, not writing nonce bytes or creating another instance. Because the environment copy stays until every module reads the pipe, this release alone does not prevent another same-user process from obtaining the secret.

## 0.21.3

- Add optional declared bus events to `CatalogEntry`, mirroring the module manifest so consumers can inspect publishers through `catalog.list`.

## 0.21.2

- Measure a frame body's read budget as time without progress rather than wall-clock time since its header. Each incoming chunk pushes the deadline out by the budget again, so a slow but moving body does not time out, while a body that stops arriving still fails after the budget. Absolute deadlines, such as the handshake's, stay fixed: arriving bytes never extend them.
- Defer deadline timeout rejection past the event loop's I/O poll phase (`setImmediate`) before failing. In Node and Bun, expired timers run before I/O polling, so if the host process's event loop was blocked by CPU-bound work or a busy thread, an armed read deadline timer could expire while incoming bytes were already sitting in the OS kernel socket receive buffer. When the event loop resumed, the timer fired before the socket's data handler could read those bytes, causing parallel calls sharing the connection to fail together with "timed out waiting for N bytes" despite no network or daemon stall. The deferred check allows pending kernel bytes to be delivered and processed before any timeout is raised.
- Add optional `bodyReadTimeoutMs` to `ConnectOptions` and `SubcProviderConnectOptions` to make the body read budget injectable.

## 0.21.1

- A cached managed route now ends permanently only when its scope ends. Other route closes, including crashes and connection loss, discard the cached route so the next call opens a fresh one; calls already in flight still fail without being resent. This fixes a regression in 0.21.0, where a long-lived client refused every later call to a module after that module crashed and was restarted.

## 0.21.0

- Classify `target_flow_unsupported` as a terminal route-open refusal, matching the golden decision table in subc-protocol 0.29.1. A target must declare `flow-scopes/v1` before it may receive a flow-scoped route.
- Add optional `scope: { owner: Principal, ref: string, scopeEpoch: number }` to direct route opens, managed calls (including binary calls), and managed closes. The selector is sent as `scope: { owner, ref, scope_epoch }`, matching the Rust protocol. Owner and ref are validated locally, and a missing, negative, fractional or unsafe epoch is refused before sending.
- Isolate managed route cache entries by the entire scope selector, apart from unscoped routes. Reconnect reopens retain the selector but never reuse a handle from an earlier connection or daemon incarnation.
- Preserve deadline-bounded retries for `scope_not_synced` and `scope_changed`. Terminal lifecycle close reasons, including scope revocation, prevent automatic managed reopens under the same selector; restart and reload still allow them.
- Scoped opens require the caller to be the scope's owner or a listed carrier. The normal owner form is a reserved principal; the daemon refuses other owner kinds.

## 0.20.1

- Queue unary and managed REQUEST frames before attaching cancellation signals so an already-aborted signal cannot send CANCEL before its REQUEST.
- On provider close, daemon GOODBYE, or fatal disconnect, reject pending reverse requests immediately, abort handler signals, and invalidate installed routes. Explicit close rejects with `provider_closed`, daemon GOODBYE with `connection_closed`, and fatal failures retain their cause.
- Match Rust and Swift header-validation precedence: a pure-header control frame with both a body and a nonzero epoch reports `pure_header_frame_with_body` before `nonzero_epoch_on_control_channel`.
- `readConnectionFile` refuses a connection file owned by any uid other than the process's effective uid, even at mode 0600, because its owner could have written their own endpoint and key. The file is opened once and the ownership and permission checks run on the opened file (fstat), so replacing the path between the check and the read cannot slip an unchecked key through. The refusal is a `ConnectionFileError`. The owner check is skipped where `process.geteuid` does not exist (Windows), matching subc-transport.
- `encodeFrame` refuses, before producing any bytes, a frame whose header the wire decoder would reject (it runs the encoded header through `decodeHeader`) and a body over `MAX_FRAME_BODY_LEN`, throwing `DecodeError` with the decoder's code (`frame_body_too_large` for the size). Every frame the SDK writes passes through it, so an invalid hand-built frame can no longer reach the socket and make the daemon drop a healthy connection. Frames built with `buildFrame` were already validated and are unaffected.

## 0.20.0 — 2026-10-02

- Export `RouteEndReason` and expose `closeReason` on `SubcError` and `SubcCallError`. Named channel reasons take precedence over legacy module-only pushes; caller closes and connection losses report SDK-side reasons. Channel reuse clears history and call retry kinds are unchanged.
- Decode all four scope close reasons as known, non-reopenable causes.

## 0.19.0 — 2026-09-30

- Add optional `onDraining(reason: RouteCloseReason, deadline: Date)` to `SubcProviderConnectOptions`. Channel-0 `module.draining` Push notices start the callback without waiting for completion, so PING and GOODBYE keep flowing. GOODBYE and connection-end reporting wait at most 2 seconds for hooks to start. Throws and rejections are contained; unknown reasons arrive as `unknown`. Undecodable channel-0 Push frames are ignored with one warning per connection.
- Document the wall-clock deadline as a no-later-than bound. To keep draining open for background work, declare a Busy self-signal in the manifest that names health gauges (work counters), and report them above zero in health metrics until work finishes; the daemon waits for those counters to reach zero or for its deadline.

## 0.18.1 — 2026-09-30

- `isRetryableRouteOpenCode` treats `scope_not_synced` and `scope_changed` as retryable, following the shared `decision_tables.json` record. The daemon returns them for scoped `route.open` requests: the first when the scope's owner has not re-synced since a daemon restart, the second when the scope changed between admission and commit. In both cases nothing was sent. Daemons that do not support scopes never return either code.

## 0.18.0 — 2026-09-30

- Add `launchNonce()`, the one reader of the launch nonce, matching `subc_os::launch_nonce` in Rust. When `SUBC_LAUNCH_NONCE_FD=<fd>:<inode>` is set (not on Windows) it takes the named descriptor only if it is a pipe with that inode holding bytes, reads it to end of file and closes it; a closed descriptor, a non-pipe, a different pipe, an empty pipe or a malformed value throws `LaunchNonceError` (`kind` `NotOpen`, `NotAPipe`, `WrongPipe`, `Empty`, `Malformed`; also `Unreadable`, `NotUtf8`), leaves the descriptor untouched and never falls back to `SUBC_LAUNCH_NONCE`. Without the variable it reads `SUBC_LAUNCH_NONCE`. The answer and its source (`fd` or `env`) are cached for the process, shared by every copy of the package in the same realm, and `process.env` is never changed. Also exported: `launchNonceOrUndefined`, `isLaunchNonceError`, `SUBC_LAUNCH_NONCE_FD_ENV`, `LAUNCH_NONCE_FD` and the `LaunchNonce`, `LaunchNonceSource`, `LaunchNonceErrorKind` types.
- Unlike the Rust accessor, which counts the waiting bytes with FIONREAD, the emptiness check is a first read (Node and Bun expose no FIONREAD). At end of file it returns nothing and consumes nothing, so an empty pipe is still refused untouched; but if the pipe's write end were still open somewhere, an empty blocking pipe would block that read instead of reporting `Empty`. The daemon closes the write end before spawning the module.
- `SubcProvider.connect()` reads the HELLO nonce through the accessor. A refused descriptor rejects `connect()` with a `SubcProviderError` coded `launch_nonce_unavailable` (`detail.kind` and `cause` carry the accessor error, the message matches the Rust SDK's) before anything is sent. A provider counts as supervised when `SUBC_MODULE_ID` is set and the accessor holds a nonce.
- `route.open` takes its consumer identity nonce from the accessor; a refused descriptor opens the route without identity.
- `ManifestInput` gains optional `provenance` (`ManifestProvenance`, mirroring subc-protocol), sent in HELLO only when declared. When declared without `launch_nonce_source`, the provider fills it with the accessor's source if the accessor holds the nonce HELLO sends.
- Behaviour change for tools a module spawns: once the module has read the descriptor, a process it spawns inherits `SUBC_LAUNCH_NONCE_FD` without the pipe, so its accessor refuses (`NotOpen`, `NotAPipe` or `WrongPipe`) instead of silently acting as the module with the inherited `SUBC_LAUNCH_NONCE`.

## 0.17.0 — 2026-09-28

- Managed calls now keep retrying a retryable `route.open` refusal for up to 90s instead of 30s (`ROUTE_OPEN_RETRY_DEADLINE_MS`). A module restart drains its routes (up to 30s), waits for the old process to stop, then boots the new one; one measured restart kept routes refused for 62.5s, which the old deadline gave up on. A call that passes `timeoutMs` stops retrying at that timeout when it comes first, and a call waiting on another call's in-flight open of the same route also stops at its own `timeoutMs`.
- Retry delays between refused `route.open` attempts are jittered ("equal jitter": half the delay is kept, half is random), so routes refused together no longer retry in lock step. The new `random` connect option injects the random source and `now` injects the clock for tests. Reconnect backoff is unchanged.
- At most `MAX_ROUTE_OPENS_IN_FLIGHT` (8) `route.open` requests are outstanding per connection, matching the daemon's per-connection limit. Further opens wait their turn in order, and a managed open's wait counts against its retry deadline. Before, a burst of opens after a restart exceeded the limit and the daemon refused the excess.
- When the retry deadline runs out, the error message now describes the most informative refusal seen during the retries (`module_reloading` / `module_warming` first, then `delegation_not_registered`, then admission pressure such as "8 binds in flight", then anything else), including its `detail.reason`, and names the most recent refusal after it when that differs. The error's `kind` (`not_sent`), `code` and `cause` are still those of the most recent refusal.
- Export `isRetryableRouteOpenCode` from the package entry, so consumers with their own retry loop share the classification instead of copying it.

## 0.16.1 — 2026-09-24

- Export `UNKNOWN_CHANNEL`, `STALE_ROUTE_EPOCH`, and `isEstablishedRouteDead(flags, code)` for evict/reopen/resend-once decisions. The managed consumer and provider use the shared predicate without changing their current retry or `not_sent` behavior. The golden table records daemon-origin flags but does not enforce them until all compatible daemons emit the bit.

## 0.16.0 — 2026-09-24

- Make `SubcProvider.closed` public: a `Promise<void>` that resolves once, when the provider will serve no more. That happens after a channel-0 GOODBYE from the daemon (supervisor restart or stop, daemon shutdown), after `close()`, or after a connection loss the provider will not recover from. It never rejects. A supervised module should `await provider.closed` and then exit (`process.exit(0)`), so a restart no longer waits for the daemon to SIGTERM it at the drain deadline. The SDK itself never exits the process.
- Add the `reconnectOnDrop` connect option. A supervised provider now ends serving and resolves `closed` when its connection drops, instead of reconnecting and re-registering, because the daemon owns its restarts. A provider counts as supervised when both `SUBC_MODULE_ID` and `SUBC_LAUNCH_NONCE` are set and non-empty. Unsupervised providers keep reconnecting as before. Pass `reconnectOnDrop: true` or `false` to override either default.
- The provider now reads `SUBC_LAUNCH_NONCE` once, at `connect()`, instead of on every HELLO. Re-registration after a reconnect echoes the same nonce.

## 0.15.0 — 2026-09-23

- Expose the daemon's machine id on `SubcProvider.machineId`, read from the new optional `machine_id` field of `HELLO_ACK` and refreshed on every re-registration, in the same way as `storage`. It is `undefined` when the daemon predates the machine id or sends a value that is not 32 lowercase hex characters; the client never mints a substitute. The id names a machine and is never an authority. `machineIdFromHelloAck` exposes the same validation.
- Live tests now give the spawned daemon its own `XDG_DATA_HOME`, so they never mint a machine id into the operator's real data home.

## 0.14.0 — 2026-09-23

- Make `unknown_module` a terminal `route.open` refusal, following the shared `decision_tables.json` record. The daemon now reports a configured-but-late target as `module_warming` or `target_unavailable` (both still retried), so what remains under `unknown_module` — a typo'd id or a peer not deployed on this host — no longer enters the managed retry loop and fails immediately instead of after the retry deadline. Callers that open a route before an unsupervised module's HELLO lands now own that retry themselves.

## 0.13.3 — 2026-09-23

- Fix an AbortSignal listener leak: a request that settled before its signal fired left its abort listener attached, so a long-lived signal reused across calls accumulated one closure per request. The listener is now removed when the request settles.
- Isolate a throwing `onRouteGone` callback: it is now reported via `console.warn` and absorbed instead of escaping the read loop, where it was treated as an unexpected drop and tore down every route on the provider's connection.
- Isolate a throwing `onBound` callback the same way. The route stays bound, since the daemon already considers it live, and the consumer can close it.

## 0.11.1 — 2026-09-05

- Add per-route fault isolation during reconnect reopen, so one refused route no longer fails waiting calls on other routes.

## 0.11.0 — 2026-09-04

- Add opaque binary request bodies and wire-flag-driven binary replies.
- Add `callBinary()` for managed routes while keeping `call()` JSON-only.

## 0.8.2 — 2026-08-24

- Add capability-addressed provider resolution from the catalog capabilities mirror.
- Add deterministic plural resolution, singular ambiguity/unprovided errors, and local identifier validation.
