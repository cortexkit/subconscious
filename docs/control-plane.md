# Control plane

Channel 0 of every connection is the control channel. Requests on it are JSON
bodies tagged by an `op` field; replies use the same `op` on a `RESPONSE`
frame, and refusals are `ERROR` frames carrying an `ErrorBody`
([`wire-contract.md`](wire-contract.md) section 5). This document lists every
operation, who may send it, and which test pins its shape.

Client-facing shapes live in `crates/subc-control/src/lib.rs` and
`crates/subc-control/src/activity.rs`. Module-facing shapes live in
`crates/subc-protocol/src/session.rs` and `crates/subc-protocol/src/scope.rs`.
The daemon dispatches them in `crates/subc-daemon/src/control.rs`.

Shape tests: every client request, response and push in sections 2 and 3 has a
golden file in `crates/subc-control/tests/golden/`, checked by
`control_wire_shapes_match_golden_json_and_round_trip` (`crates/subc-control/tests/golden_json.rs`). Every module-facing body in
sections 4 and 5 has a golden file in `crates/subc-protocol/tests/golden/`,
checked by `protocol_wire_shapes_match_golden_json_and_round_trip` (`crates/subc-protocol/tests/golden_json.rs`).

## 1. Rules that hold for every operation

1. **Unknown fields are generally ignored.** Most legacy request bodies let an
   older daemon silently drop a field it does not know. A sender that depends
   on a new field first checks that the daemon advertises the capability that
   introduced it (section 6). Scope records and selectors, standalone `config.*`
   requests, and `supervisor.authorize_module_control` refuse unknown fields.
   Scope tests:
   `scope_records_refuse_unknown_fields_at_every_level` (`crates/subc-protocol/tests/golden_json.rs`) and
   `scope_selector_refuses_unknown_principal_fields` (`crates/subc-protocol/tests/golden_json.rs`).
2. **A new behaviour that must not degrade silently is a new op.** An unknown
   op is refused (`unknown_control_op` from a client connection,
   `unsupported_control_frame` from a module connection), while an unknown field
   is dropped. That is why blue/green restart is `supervisor.swap` and not a
   flag on `supervisor.restart`. A body that names a known op but does not
   decode is refused `invalid_control_body`.
3. **Absent is not zero.** Optional reply fields are omitted when the daemon
   has no value. A missing field means "not reported by this daemon", never
   `0`, `false` or empty.
4. **Privileged operations name their effect.** The operations marked
   *privileged* in section 2 change what runs. With
   `privileged_operator_prompt: "enforce"` in the daemon config the daemon asks
   the person at the machine to approve each one before acting, naming the
   operation and the path of the requesting program (see
   [What a question shows](#what-a-question-shows)). With the default, `"log"`, it logs
   that a prompt would have been shown and proceeds. Some operations, such as
   in-place daemon upgrade, always enforce. The live `confirm_module_control`
   setting can also require Verify it's you regardless of the legacy mode
   (see [Module-control approval](#module-control-approval)). Tests:
   `privileged_operator_prompt_defaults_to_log_and_accepts_both_modes` (`crates/subc-daemon/src/daemon_config.rs`),
   `privileged_restart_approval_holds_dispatch_until_provider_approves` (`crates/subc-daemon/src/operator_confirm/tests.rs`) and
   `privileged_restart_decline_never_dispatches` (`crates/subc-daemon/src/operator_confirm/tests.rs`).

### What a question shows

The daemon's own questions, in the system's prompt as well as in an operator
review, leave out what people can't check: checksums, code hashes and process
numbers. They name the requesting program by its path, with `~` for the
person's home folder, because a bare name is a claim that anybody can choose.
If the system didn't name it, the text says "a program that CortexKit can't
identify". An example:

```text
Update the CortexKit service without a restart — requested by ~/.local/bin/ck
```

The live setting [`question_details`](operating-the-daemon.md#safety-levels-and-live-daemon-settings)
adds the checksum of a new program and the process number of the requesting one.
It also adds the path of a setting when the question can use a title. It changes
only the words, never which question is asked or where. The audit and the logs
hold these details either way.

For a part whose captured program carries CortexKit's first-party mark, the
question can say `Change "Foreground wait window" of Agent Foundational Toolkit from 15000 to
20000. It counts at once.` For another program, or when the title does not fit,
the question uses the setting's path. It names the sources only if the value
stays the same and its source changes.

The check code of an operator review stays visible without the setting, because
the person compares it with a second copy. Don't hide it. A value in a settings
change is shown as it is, too.

The text is a sentence of its own on Linux (window or terminal) and Windows.
macOS writes "Subconscious is trying to " in front of it and a period behind it,
so there the first letter becomes small and a closing period or question mark is
left out. Text from a module is never changed.
Tests:
`questions_show_no_checksum_and_no_process_number_by_default` (`crates/subc-daemon/src/privileged_prompt.rs`),
`a_change_of_question_details_counts_for_the_next_question` (`crates/subc-daemon/src/operator_confirm/question_details_tests.rs`),
`operator_review_app_confirm_maps_provider_results_without_backoff` (`crates/subc-daemon/src/control/operator_review/tests.rs`) and
`a_reason_reads_on_behind_the_program_name_that_macos_writes` (`crates/subc-presence/src/lib.rs`).

### Causes of the service

For the refusals below, the service adds one entry to `detail.causes` with
`module: "subc"`. The existing error code, message, reason and retry verdict
are unchanged. Errors in the request itself do not get a cause. A module's own
route refusal is passed on unchanged. `ck-subc --causes` prints the service's
`cortexkit.causes/v1` list offline; the same file is published beside the release
archives as `causes-subc.json`.

| Verification cause | Group | When it is sent | Values |
|---|---|---|---|
| `verify_another_open` | `wait` | Another question is open or the queue cannot take another one. | — |
| `verify_declined` | `permission` | The person declined. | — |
| `verify_failed` | `defect` | The service could not complete its verification check. | — |
| `verify_needs_setup` | `settings` | The verification prompt needs setup. | — |
| `verify_no_password` | `sign_in` | The local account has no password. | — |
| `verify_nobody_here` | `permission` | No one is signed in at a screen that can answer. | — |
| `verify_not_for_root` | `other` | The service runs as root, so nobody can be asked. | — |
| `verify_not_possible` | `other` | Verification isn't supported on this system. | — |
| `verify_only_in_app` | `permission` | The action cannot ask from the terminal. | — |
| `verify_timed_out` | `permission` | The question expired in the queue or before an answer. | — |
| `verify_wait_a_moment` | `wait` | Too many declines paused new questions. | `until`: Unix milliseconds, using the delay in `retry_after_ms` |
| `verify_withdrawn` | `other` | The question was taken back. | — |
| `verify_wrong_password` | `sign_in` | The password did not verify or the password question was closed. | — |

Each route-opening cause includes `module`, a `thing` of `module` containing
its id and a title when the service knows it from the release catalog.

| Route-opening cause | Group | When it is sent |
|---|---|---|
| `part_busy` | `wait` | The part is reloading, updating, recovering from a daemon handover, or temporarily cannot accept new routes. |
| `part_coming_back` | `wait` | A backup is being brought back, and the part starts again when its data is back. |
| `part_needs_update` | `update` | The target or a required capability is not provided. While an installed, enabled module that provides the capability isn't registered yet, it's `part_starting`. |
| `part_not_installed` | `not_found` | The part is unknown here or was removed. |
| `part_not_working` | `other` | The part is not ready and its current process last reported failing health. |
| `part_settings_unreadable` | `settings` | The service can't read its record of approved settings, so it starts no part. |
| `part_starting` | `wait` | The part is starting or is not ready yet. |
| `part_stopped` | `other` | The part stopped, failed or disappeared while opening the route. |
| `part_switched_off` | `settings` | The part is disabled. |
| `part_waits_for_settings` | `permission` | Settings protection holds the part until a change of its settings or program is approved. |

Only a refusal that still permits retrying in place can report a `wait` cause,
with one exception: `part_coming_back` stands beside `detail.expected_back: false`.
The person has to wait, and a program must not retry, because a restore can take
hours. A program decides by `expected_back`, never by the cause.

## 2. Client requests

Any authenticated connection that has not registered as a module may send
these; `ck` is such a client. A connection that has sent `HELLO` may send only
the operations in section 5, the `activity.*` operations, `app.open`, and
`connection.describe`; any other request
from it is refused `unsupported_control_frame` (`handle_control_frame_timed` in
`crates/subc-daemon/src/control.rs`). A module that calls other modules does
so over a second, client connection. Test:
`privileged_registered_module_restart_is_unsupported_in_both_modes` (`crates/subc-daemon/src/operator_confirm/tests.rs`).

| Op | Purpose | Notes |
| --- | --- | --- |
| `server.describe` | Protocol version, advertised ops and capabilities, connected client count, counters, build commit and lock digest, capability-requirement status, machine id, data-volume status (`disk`), whether [Verify it's you](#can-the-person-confirm-here) can be asked here (`operator_prompt`), and the answering daemon's `pid` and `uptime_ms` (including time spent asleep). | `build_git_sha`, `build_lock_digest`, `machine_id`, `disk`, `operator_prompt`, `pid` and `uptime_ms` are absent from daemons that predate them. The daemon's version is in the connection file and the handshake, not here. |
| `app.open` | Ask the daemon to start a verified release or explicitly trusted development build. | Unprivileged; starting an app grants nothing. Standalone request/reply bodies, not variants of the exhaustive control enums. |
| `app.show_watch` | Watch for pages to show in Alfonso. | Requires the same current `alfonso-desktop` mark as `operator.review_watch`. |
| `app.confirm` | Ask the person at this computer to confirm a desktop action. | Only a trusted `alfonso-desktop` client connection may call it. Always requires interactive presence. |
| `connection.describe` | Read the daemon's facts about the caller's own connection. | Unprivileged, never prompts, and cannot inspect another connection. Standalone request/reply bodies. |
| `operator.review_watch`, `operator.review_answer` | Show and answer [operator reviews](#desktop-review-watch-and-answer) for local routes. | Both require a current `alfonso-desktop` mark on the connection. |
| `permission.setup_watch`, `permission.setup_inventory`, `permission.setup_resolve` | Follow modules' requests for help with a macOS permission, list the programs that need one, and look up one installed program. | macOS only. Each requires a current `alfonso-desktop` mark on a local connection and never shows a prompt. See [which file a person drags](#which-file-a-person-drags). |
| `catalog.list` | List installed modules and their [catalog state](#catalog-state). Optional `module_id` narrows the list to one module. Optional `provides` narrows it to the modules whose manifest declares that capability under `provides`, running or not; `module_id` goes before it. A service before 0.25.46 ignores `provides` and sends the whole list, so a client still looks at each row. | An unknown id or capability gives an empty list, not an error; [`catalog_complete`](#is-the-list-complete) says whether that means the module isn't set up here. Configured modules remain listed when stopped or disabled. Children configured with `protocol: "none"` are not listed. |
| `catalog.watch` | Follow catalog generations on channel 0. | Registrations, lifecycle state changes and changes of `catalog_complete` advance the generation. The first `STREAM_DATA` reports the captured generation; later advances may coalesce behind backpressure. Cancel by correlation id and refresh the catalog after reconnect. |
| `updates.status` | Read the latest update check, optionally requesting a fresh one. | Unprivileged; see [Update checks](#update-checks). |
| `updates.watch` | Read a complete update snapshot and follow changes on channel 0. | Unprivileged; see [Update checks](#update-checks). |
| `computer.read` | Read this computer's portable parts, health, resources and update snapshot. | Owner's app or the launched Connected Devices module; see [Computer snapshots](#computer-snapshots). |
| `computer.watch` | Follow complete portable snapshots on channel 0. | Same admission as `computer.read`. |
| `computer.notes` | Read release notes for one pending update row. | Same admission as `computer.read`. |
| `trust.keys_get` | Read the signed list of CortexKit signing keys. With `"refresh":true` the daemon asks the internet for a newer list first. | Any client may read the stored list; only the desktop app may refresh it. Listed and known only on a daemon that keeps a list. See [Signing key list](#signing-key-list). |
| `route.open` | Open a route to a target (section 2.1). | Reply: `route_channel`, `route_epoch`, optional `target`. A spawn-bound `target` of kind `spawn` carries `effective_declarations_digest` alongside the unchanged `approved_declarations_digest`. |
| `route.poll` | Read a bound route's last status (`kind: "status"`) or whether its module process is live (`kind: "liveness"`). | Answered from the daemon's own state; the module is never asked. |
| `supervisor.list` | Supervised modules with state, health, restart counts and policy. | `health` includes the optional [daemon observation](#observed-module-health). `configured_enabled` is from the approved generation when stamped, otherwise the daemon's loaded configuration. Runtime `enabled`, health and launch observations remain in-force supervisor state, not an assertion that approval activated it. Optional [`subtree`](module-subtree-memory.md) reports memory including child processes beside the unchanged per-process `resources`, with an explicit source and process count or unavailability reason. |
| `supervisor.health` | Cached health for every supervised module, including the optional [daemon observation](#observed-module-health). | Each entry's optional `summary` is the module's plain sentence for people from its latest answer, relayed only when it passes the summary rule in [module-surface.md](module-surface.md#5-health) and omitted otherwise. The entry may carry [structured `causes`](health.md#2-wire-contract-subc-protocol-bump--batch-with-tooldescription) beside it. Text readers use `summary` as the module's health line; without it, show a fixed line for the module's status. `detail` is operator text. |
| `supervisor.health_probe` | Send one fresh `health.check` to a module and return its answer. | Refused `health_not_advertised` when the module did not list `health.check` in its HELLO `control_ops`. Carries optional `summary` and `causes` under the same rules as `supervisor.health`. |
| `supervisor.routes` | Live routes served by one module or every module. | Answered from the forwarding table; safe during a drain. Each route may include diagnostic `opener` information: `connection_id`, `transport` (`local` or `tcp`), and, for a local endpoint, the accept-time peer `pid` if known. `command` is the process's short name at reply time and is omitted if the opener has exited or the name cannot be read. No PID lookup is done for TCP. |
| `supervisor.provenance` | Daemon-observed process facts beside module-declared build facts. | |
| `supervisor.stderr_tail` | Retained stderr for one module, bounded by `max_lines` and `max_bytes`. | |
| `supervisor.processes` | The current census for `module_id`, with process identities, executable names, roles, cumulative CPU and native memory. | Root first, then descending memory; capped at 256 with `truncated`. A stopped module returns an empty census with `state`; a running module without a census returns `resources_unavailable` with `retry_after_ms`. `memory_kind` labels the individual counters, not the aggregate container counter. |
| `supervisor.logs` | Merge `module_id`'s log files and captured stderr. Optional `levels`, a case-insensitive `text` substring (up to 200 characters), `limit` (1–1000, default 200), and an opaque `before` cursor. | Oldest first within the page. Unleveled lines are included only without `levels`. Lines longer than 4 KiB have a `cut` marker. Pass the reply's `before` back with the same filters to read older lines. The refusal `log_cursor_stale` means that the service can't tell anymore where that page ended, for example after an update: drop the loaded lines and ask again without `before`. Test: `supervisor_reads_live_logs_cursor_reveals_nothing_and_never_guesses` (`crates/subc-daemon/src/control/supervisor_reads_tests.rs`). |
| `supervisor.logs_subscribe` | Follow the merged logs with the same filters and initial `limit`, but no paging cursor. | Channel-0 `STREAM_DATA` starts with `event: "snapshot"`, then sends `event: "line"` for each matching line. Skip unknown events. A connection can have 24 open log subscriptions; cancel by correlation ID. Restarts and rollover keep the stream open. Removal ends it with `module_removed`. |
| `supervisor.terminals` | Retained process exits for one module. | Read off the supervisor command channel, so it answers even when supervision of that module has failed. |
| `supervisor.spawn_snapshot` | The live supervised processes and the spawn-event cursor, read atomically. | |
| `supervisor.spawn_subscribe` | Replay spawn events after `since`, then stream new ones. | Refusals: `spawn_cursor_incarnation_mismatch`, `spawn_cursor_too_old`, `spawn_subscriber_lagged`. Tests: `spawn_snapshot_then_subscribe_has_no_overlap_or_gap` (`crates/subc-core/tests/supervision.rs`), `spawn_subscribe_refuses_stale_and_foreign_cursors_with_typed_details` (`crates/subc-core/tests/supervision.rs`), `lagged_spawn_subscriber_receives_a_terminal_lagged_error_after_its_queued_frames` (`crates/subc-daemon/src/supervise/spawn_subscriber_lag_tests.rs`). |
| `supervisor.restart` | Drain and restart a module. Optional `drain_timeout_ms` overrides the configured drain limit for this restart; `0` tears down without waiting. With no limit set anywhere, the restart waits up to 30 seconds, or up to 10 minutes for a module that declares `accepting-drain/v1` and has registered. `supervisor.list` reports the limit in force as `drain_timeout_ms`. A rescan updates the configured limit for the next drain. | Privileged. |
| `supervisor.drain_now` | `{module_id}` ends the current accepting drain early, without starting another restart. Reply: `{module_id, ended}`; `ended: false` means there is no accepting drain left to end. An unknown supervised module id is refused as for restart. | Client connections only. Logged with the caller; no approval prompt, because the restart has already been authorized and happens in any case. |
| `supervisor.swap` | Blue/green restart: start a replacement beside the running process and cut over when it reports ready. Optional `ready_timeout_ms` (default 100 s). | Privileged. Refused unless the module is configured `overlap: "safe"`. Test: `swap_of_an_exclusive_module_is_refused_and_spawns_nothing` (`crates/subc-core/tests/forwarding.rs`). |
| `supervisor.reload` | Drain a running module's routes, stop its process and spawn it again; routes close with reason `reload`. The answer comes when the new process has registered, or after the module's `register_timeout_s` at the latest. | Privileged. Refused for a disabled module. |
| `supervisor.set_enabled` | Stop and disable, or enable and start, a module. Enabling a module that is down after its crash budget ran out starts it again. | Privileged. Held in memory only, not written to `subc.jsonc`. Unstamped, an applying rescan restores configured enabled for every module. Stamped rescans cannot apply configuration. |
| `supervisor.stop_for_update` | `{module_id, within_ms?, end_helpers?}`. Stop a module as a restart does, without starting it again, and open an update window of `within_ms` (default 600000, 10 minutes). Replies `{op: "supervisor.stop_for_update", module_id, applied, until_ms}`, where `until_ms` is the window's end in Unix milliseconds; `applied` is false when the module was already stopped, and the window opens either way. While the window is open, `route.open` refusals say the module is coming back (section 2.1), and `supervisor.list` and `supervisor.health` entries carry `update_hold_until_ms`. | Privileged, with the same approval as `supervisor.set_enabled`. `within_ms` of 0 or above 1800000 (30 minutes) is refused `invalid_params` before anything stops. The window ends at any successful `supervisor.set_enabled` for the module (start or plain stop) or at its deadline; at the deadline the module stays stopped and the daemon logs one warning. Held in memory only: a daemon restart drops it. A new op rather than a field on `supervisor.set_enabled`, so a daemon without it refuses the request instead of doing a plain stop; check `subc_ops` first. |
| `supervisor.rescan` | Unstamped, re-read `subc.jsonc` and reconcile the supervised set. `preview: true` computes changes without applying them. A module that can't be changed or started doesn't stop the others: every other change is applied, and `rescan_failed` then names each module that failed and why. | Privileged unless preview. An unstamped preview does not open module programs or record a proposal. Stamped apply returns `config_gated` without asking you to verify your presence. Stamped file previews and rejected applying rescans still record file changes as a proposal; previews compare against approved entries. |
| `supervisor.rescan_checked` | Preview client-supplied candidate text, or apply a file whose hash and staged generation match a preview. | Privileged unless preview. Candidate preview records nothing. Stamped checked apply returns `config_gated` before the legacy prompt, with the existing request shape unchanged. |
| `supervisor.authorize_module_control` | Ask for approval to perform module-control operations on this connection. | No request fields beyond `op`. See [Module-control approval](#module-control-approval). |
| `supervisor.release_reserved` | Forget the retained reserved id of a retired module, so another process may register it. | Privileged. While stamped, membership comes from the approved generation, not a proposed file re-add. |
| `activity.record`, `activity.query`, `activity.subscribe` | The activity ledger. | Accepted from client and module connections; who may call each is in [`activity-ledger.md`](activity-ledger.md). |

Use `"module_id": "subc"` in `supervisor.logs` or `supervisor.logs_subscribe`
for the CortexKit service's own log. These calls merge `logs/subc.<date>.log`,
the older `logs/subc.log`, and redirected stderr in `subc.log` beside the `logs/`
directory, including numbered rolls. The same access rules and filters apply
as for a module. `subc` is reserved: it cannot be configured or registered as a
module. A service log subscription ends when the connection closes (including
when an update replaces the service), not with `module_removed`. A cursor from
before the service was replaced returns `log_cursor_stale`, even if the files
stayed in place.

A stamped `supervisor.rescan` preview can return two retryable refusals:
`rescan_program_observation_timeout` means the program observation ran out of
time, including any wait for another preview; `rescan_proposal_changed` means
the inputs changed while the daemon was observing them on both attempts. The
separate `rescan_config_read_timeout` refers to reading `subc.jsonc`.

`server.describe.disk` is sampled at startup and once a minute. It reports the
daemon's data directory (`path`), the volume's `available_bytes` for the daemon's
user, its `total_bytes`, the low-space state (`low`), and the Unix time of the
sample in milliseconds (`checked_at_ms`). The daemon checks the nearest existing
ancestor if the data directory does not yet exist. The field is omitted while
there is no sample or the latest measurement failed. `low` becomes true below
2 GiB or below 1% available space, and clears only when at least 2.5 GiB and
1.25% are available.

<a id="can-the-person-confirm-here"></a>
`server.describe.operator_prompt` says whether "Verify it's you" can be asked on
this computer. Read it before you show a code or start something that ends in that
question. Reading it asks nobody. It has a `state`, a `message` and sometimes a
`reason`:

| `state` | `reason` | Meaning |
| --- | --- | --- |
| `ready` | absent | The check is set up and, as far as anyone can tell without asking, the account has a password. macOS and Windows always answer this. |
| `setup_required` | `rule_missing`, `rule_outdated` | Linux: `ck setup operator-prompt` must run once. An outdated rule still works in the desktop's window, so it counts only when the account has no graphical session. |
| `password_missing` | absent | Linux: the account has no password that could be typed. |
| `not_possible` | `no_polkit`, `root_user` | polkit isn't there, or the daemon runs as root. |

`message` is finished text for the person, with the account's real name; show it as
it is. `ready` doesn't promise that a given command has a terminal to be asked in.
The daemon reads the facts again when they are older than two seconds. The member is
absent from older daemons and when the facts couldn't be read within a second: go on
then, and let the request itself answer. Treat an unknown `state` the same way.
Samples are in
[`server-describe-operator-prompt-v1`](../vectors/server-describe-operator-prompt-v1/README.md).

A successful privileged operation that has no other result answers
`supervisor.ack` with `module_id` and `applied`.
Lifecycle acknowledgements are unchanged; they do not carry configuration
values. To compare a start or stop with the configuration, read the target's
`supervisor.list` entry after the acknowledgement. Its optional
`configured_enabled` is the module's `enabled` value in the approved generation
(or loaded configuration while unstamped), not a fresh disk read. The field is absent when there is no
configured entry (for example, a daemon without a config file), and on older
daemons. Absent values are omitted rather than serialized as `null`, preserving
older list-entry bytes.

`supervisor.list` can report three more optional fields per module:

- `version` is the release of the program running now, or the installed
  program's release if the module is stopped.
- `installed_version` is present only when a different known version is on disk
  and will take effect at the next restart.
- `comes_with` names the component whose release carries the program when it isn't
  the module's own component. For example, `ckbus` and `mcp-stdio-adapter` come with
  `core`. `magic-context` is the `mc` component's own module.

These are installer-receipt observations, not versions declared in HELLO. A
missing receipt or entry, a program whose bytes differ from the receipt, or an
unknown running image leaves the fields absent. They can also be absent briefly
while the daemon measures a new process or refreshes the installed versions.
During an in-place daemon upgrade, a process that keeps running can recover its
version if the daemon can still match it to the installed program. It does not
guess from a newer file on disk. List requests use the cached observations; they
do not read the receipt or hash programs for these fields.

The list's `daemon.release` is the CortexKit release of `ck-subc` (for example,
`0.25.79`). The existing `daemon.version` is still the daemon library's version.
`release` is omitted when the binary did not supply it. See the [list
examples](../vectors/supervisor-reads-v1/README.md).

When a module-control operation, a module-control grant, or an in-place daemon
upgrade needs the local OS prompt, the daemon also opens an [operator review](#operator-review)
on the marked Alfonso Desktop and through Connected Devices when it advertises
review support. The local prompt's text, queue and provider rules are unchanged.
An existing grant or an operator-app shortcut does not open a review. The first
valid approval or decline wins; a decline on any surface counts toward the same
caller cooldown. The other surfaces close on that decision, expiry, cancellation
or loss of the requesting connection. Other privileged prompts are unchanged.

### Observed module health

List and cached health rows include `observed` when the daemon has data for a
module. `state` is `ok` or `unhealthy`; readers should tolerate new values. The
Unix millisecond `since_ms` marks when the reported state began. An unhealthy
observation includes a `reason` code and human-readable `detail`. The existing
`health` or `status` field shows the worse of daemon-observed and module-reported
health: an observation may raise it to `failing`, but does not replace `failing`
or `unresponsive`. If overridden, `observed.module_status` preserves the module's
own status. A fresh `supervisor.health_probe` still returns the module's answer.

The daemon evaluates these conditions every ten seconds:

- `not_ready`: a running module is unregistered or declared not ready for more
  than two minutes or its configured registration timeout, whichever is longer.
  The detail counts opens the daemon refused with `module_warming` for those
  reasons. A missing required provider does not make the dependent unhealthy.
- `calls_failing`: in two minutes, at least 20 terminal replies and errors for
  at least three distinct callers (a caller is the `harness` and `session` pair
  from the route's bind identity). The error share must be at least 25%
  and at least 25 percentage points above its trailing six-hour error share,
  excluding the current two-minute window. This condition is
  measured but does not currently change health. Only module-authored terminal
  replies on bound routes count; the daemon does not inspect their bodies.
- `no_replies`: no terminal reply (`Response`, `Error`, or `StreamEnd`) on any
  bound route for at least 60 seconds, at least five non-subscription requests
  in flight, at least three of those admitted after the last terminal reply,
  the oldest of those at least 60 seconds old, and at least one ordinary
  admission in the last 60 seconds. A held subscription doesn't count as demand,
  and non-terminal watch updates don't count as replies.
- `restart_loop`: at least two automatic restarts for the same cause within
  fifteen minutes. An operator or placement restart, reload or swap clears the
  history instead of adding to it. Starting a different program file also clears
  the observation and gives the module a fresh crash budget. Automatic restarts
  of the same program keep counting. The observation changes no restart rule.

`observed.counts` reports `window_replies`, `window_errors`, `distinct_callers`,
`usual_error_share` (a fraction from 0 to 1), `exceeds_threshold`, and `enforced`
(false in measuring mode). `not_ready` ends as soon as the module is ready, and
`no_replies` as soon as it has replied and the condition no longer holds. Any
other reported failure, and `no_replies` when the calls ended without a reply, clears after its condition has been absent for two
minutes. Each condition's entry and recovery are logged and
recorded as `subc.module_observed_unhealthy` and `subc.module_observed_recovered`
in the activity ledger.

A replacement child starts with fresh readiness, silence, and short-window
reply observations; the daemon keeps its older reply baseline. Every new daemon
incarnation, including an in-place takeover, starts observed health fresh.

### Update checks

Both operations are advertised in `subc_ops` and are available to Direct and
operator-app client connections. Neither installs or stages updates. The daemon
runs the installed `ck` after publishing its connection file and then ten
minutes after the previous check ended, whether it succeeded or failed. Only
one check runs at a time.

Send `{"op":"updates.status"}` or `{"op":"updates.status","refresh":true}`.
The channel-0 `RESPONSE` body is the snapshot itself (no `op` wrapper):

| Field | Meaning |
| --- | --- |
| `report` | A [`ck.upgrade.check/v1`](ck-json.md#ckupgradecheckv1) report, or null until the first check ends. A null `report` means no result yet; a report with `app: null` means the app's installation state is unknown, not that it is absent. |
| `refreshing` | True from daemon start until the first check ends, and during every later check. During a later check `report` is still the previous result. |
| `app_placement` | The last result of keeping or placing a new version of the app: `{version, sha256, state, reason, at_ms, error}` with `state` `waiting`, `placed` or `failed`, and `error` `{code, message}` or null, with `needs_glibc` for the code `app_needs_newer_system`. `reason` says why it waits (`app_running`, `app_state_unknown`, `busy`, `placing`), or is null; it is as old as the report. Null if there is none. The same value is in the report. |
| `apply` | The newest run of `ck upgrade`, from the app or a terminal: `{run_id, state, result, plan_digest, started_at_ms, finished_at_ms, reason, error, progress?, worse?}` with `state` `running`, `succeeded`, `failed` or `interrupted`. While it runs, `progress` is `{phase, part?, done, of, done_bytes?, total_bytes?}`. `worse` lists the ids of parts that ran well before but don't after an update that changed something. `[]` means no part got worse; older writers or a run unable to compare health leave it out. Null if there is no run. The same value is in the report when a report is available. |
| `undo` | Reserved, always explicit null. |
| `refresh` | Present only in the reply to a caller that sent `refresh: true`. `pending`: the first scheduled check has not started and will satisfy the request; no additional child starts. `started`: the request started a check. `running`: a check was already running. `throttled`: a check ended less than 60 seconds ago, including a failed check. The service checks once more when the 60 seconds are over. When a run of `ck upgrade` ended after the last check (`apply.finished_at_ms` is later than `checked_at_ms`), it doesn't wait: the check follows at once, and until it ends `updates` may still list what the run installed. |

When the newest finished run records which parts ran well before, the service
follows `worse` for ten minutes after the end, leaving out parts you stop or
switch off and removing those that recover. After that it keeps the last list
until a new run starts or the service restarts; a restart falls back to the
recorded list if the ten minutes are over.

Report fields and the reasons returned by `ck` are defined in the linked
schema. The daemon relays valid reports with unknown fields and code strings
intact, including the optional `changelog` (dated Markdown for each version)
and `changelog_in` on update rows. The same notes go through the status watch.
Older `ck` reports can omit both. If the check process fails, the daemon returns an unavailable report
with the following reasons:

| `index.reason.code` | Meaning |
| --- | --- |
| `ck_missing` | The installed `ck` executable was not found. |
| `check_timeout` | The child did not exit and close stdout within the 120-second deadline. |
| `check_unreadable` | The child could not be run or read, exited nonzero, exceeded 2 MiB of stdout, or did not return exactly one valid report. |

For these failures, `checked_at_ms` is the attempt's end, `signed_at_ms` and
`plan_digest` are null, and `updates` and `held` are empty. `app` and `unmanaged`
are carried over from the last parsed report, or are null and empty,
respectively, if no report has been parsed. The diagnostic report file is not
used to seed status after a restart.

Send `{"op":"updates.watch"}` to subscribe. There is no separate `RESPONSE`:
the first channel-0 `STREAM_DATA` frame on the request correlation id contains
`{"kind":"status","status":{...}}` with the complete captured snapshot. Every
later status change uses the same body, with no `refresh` field. Capture and
registration are atomic: the opening includes all earlier changes, and later
changes arrive in order without coalescing. Changed release notes count as a
status change, even when the update plan digest is unchanged. A client does not
need a preceding status read.

The per-subscriber queue holds four changes, separate from the opening.
Publishing never waits for a subscriber's I/O. If a fifth change arrives while
the queue is full, the subscriber receives the four queued changes and then a
terminal `ERROR` on that correlation id with code `updates_watch_lagged`.
Subscribe again for a new complete snapshot; the daemon does not replay missed
changes. Cancel on channel 0 with `CANCEL` and the subscription's correlation
id, or close the connection. A duplicate active subscription on the same
connection and correlation id gets `duplicate_subscription`; cancelling an
unknown subscription gets `unknown_subscription`. Malformed requests get
`invalid_control_body`.

See the recorded [update vectors](../vectors/updates-v1/README.md) for reply
and watch-frame samples.

While a run is in progress, `updates.status.apply.progress` is present once its
phase and plan are known: `{phase, part?, done, of, done_bytes?, total_bytes?}`.
`done` and `of` count parts. A phase such as `download`, `backup`, `install`,
`restart`, `check` or `sharing` may have a part; byte figures are present only
when the journal has them for the current phase and part. The phase is an open
string. A finished run has no `progress`.

### Computer snapshots

`{"op":"computer.read"}` reads a `ck.computer/v1` snapshot. The reply adds
`"op":"computer.read"` beside the snapshot members; `computer.watch` sends
`{"kind":"status","status":{…}}` in channel-0 `STREAM_DATA`; all SDKs return
the bare snapshot. There is no `refresh`. Use a direct connection of the owner
or the supervised Connected Devices registration. A different module, including
one with a reserved name, is not admitted. An older daemon returns
`unknown_control_op` to apps that ask.

The snapshot has `read_at_ms`, `cortexkit`, `parts`, `updates` and
`update_from_here`. `cortexkit` carries the release and start time when known,
the system (`linux-arm64`, for example), and available daemon resource figures.
Parts carry the same `module_id`, `state`, `enabled`, `live`, versions (`version`,
`installed_version`, `comes_with`), `stopped`, `next_retry_at_ms`, drain facts,
`health`, `resources` and `cpu_last_hour` as `supervisor.list`, when available.
`waits_for_previous: true` conveys the wait without a process number. Each
part also has a display `name`, `health_line`, `causes` and `checked_at_ms` if
probed. `health_line` uses the public summary or a fixed status line; a part
that cannot report health has `not_reported`, not a failed health check.

`updates` projects the cached check and current run. It keeps the plan digest,
all its rows (a new part has `from: null`), app state, apply progress and app
placement. It keeps `changelog_in` row references, but excludes `changelog`
(including its nested `earlier_missing`), unknown report extensions and local
diagnostics. Local process numbers, paths, launch lines, exit codes, logs and
operator details are not part of this snapshot. Unknown members and new
state, health, phase and refusal strings are allowed.

`update_from_here` is `{possible: true}` or
`{possible: false, code, sentence}`. Codes are `nothing_to_update`,
`update_running`, `asks_there`, `unfinished`, `not_checked_yet` and `no_room`
(the check found that the backup wouldn't fit). The read does not check for
updates. `approvals`, when present, lists the usable approvals in fingerprint
order (`by`), one per device: `{plan_digest, good_until_ms, issued_at_ms, by}`.
`issued_at_ms` is the text that was signed. Older services sent one `accepted`
object instead. Starting any run ends all of the approvals, even if the run
fails without changing the plan.
Show the sentence for a new refusal code rather than assuming it allows an update.

The first watch event is the current object. While at least one watch is open,
one shared producer checks every two seconds; resource-only changes are sent
at most every ten seconds. There is no polling with no watches. A slow reader
receives the queued objects and then `computer_watch_lagged`; subscribe again
for a fresh object. Cancel the watch with channel-0 `CANCEL` or disconnect.
The encoded object is bounded at 128 KiB. Long sentences end in `…` if cut;
causes and optional per-part resource figures can be omitted to keep every
part. If even that cannot fit, a read returns `computer_snapshot_too_large`
and a watch waits for the next snapshot that fits.

See [computer snapshot vectors](../vectors/computer-read-v1/README.md).

### Starting an update from another computer

Only the current supervised Connected Devices registration can call these
channel-0 operations. `device` is the fingerprint of the paired device's
static key, and `pairing_id` comes from the current pairing, not from its
request. Connected Devices still checks access before forwarding each call.
Use these operations only when the module's `HELLO_ACK` lists
`update-consent/v1` in `subc_capabilities`. Older services can list all three op
names without providing the same approval guarantees.

* `updates.accept`: `{device, pairing_id, plan_digest, approval: {statement,
  signature}}`. Both approval members use base64url without padding. The
  service verifies the `ck-update-consent/v1` statement with its own approver
  list and checks the signed row for the computer. A new approval must be at
  most ten minutes old, allowing five minutes of clock difference. Each device
  can keep one approval; an earlier or equal signed time cannot replace its
  latest acceptance or withdrawal. The computer must allow remote updates, and
  the plan must still match. Repeating the identical, still usable approval
  returns the same `{accepted: true, plan_digest, good_until_ms}`. The deadline
  is two hours after the earlier of the signed time and the time of acceptance.
  If the plan changed, read it again and ask the person anew.
* `updates.start`: `{device, pairing_id, plan_digest}`. Starts the kept plan
  with a backup and replies `{run_id, plan_digest}` once its worker writes the
  first run record. The run is recorded before it downloads or stops anything.
  Repeating the start returns the same `run_id`, even after
  the service restarts. The service rechecks the exact signed statement against
  its current list, for this computer, device, pairing and plan. Removing the
  key ends its approval even if the key is allowed again. `updates.apply.by`
  and `updates.apply.issued_at_ms` (the signed time as text) are shown only for
  a run the service started with that approval.
* `updates.withdraw`: `{device, plan_digest, issued_at_ms?}`. If provided,
  `issued_at_ms` is a string of decimal digits, copied from the approval being
  withdrawn. The computer remembers it for a device fingerprint of 32 lowercase
  hexadecimal digits even if the device hasn't enrolled or the approval hasn't
  arrived. It refuses a later delivery of the same or an earlier statement.
  A newer approval is unaffected. Time more than five minutes ahead is `clocks_differ`.
  Omit `issued_at_ms` to withdraw only a kept approval for that device and plan.
  The reply is `{withdrawn: true}` when something was remembered or ended, and
  `{withdrawn: false}` otherwise. It never stops a run.

Replies carry the request's `op`. A refusal is a channel-0 error with a code
and a sentence. An invalid signer or proof is `not_an_approver` or
`bad_approval`. `approver_waiting` means that the approval fits in every way, but
the device's key still [waits](#keys-that-may-approve) for a person's yes at the
computer. The service asks for it there at that moment; a repeat while the
question is open starts no second one. It keeps nothing of the approval, so the
device can send the same one again after the yes, as long as it is fresh.
Nothing starts by itself. An expired approval is `approval_expired`, and one from more than five
minutes in the future is `clocks_differ`. An app can notice the difference
before it asks: `read_at_ms` of `computer.read` is the computer's clock.
`not_accepted`
means no matching approval is kept, and `plan_stale` means the plan no longer
matches. `update_running` includes `detail.run_id`. `not_detached` means the
computer could not start a worker that would survive replacing the service;
no update started. A signed approval does not grant authorization for any
other service operation. If the safety level is changed while an update runs,
the computer can still ask; without an answer the update ends.

For `config.show` of the daemon's effective user settings, the top-level
`may_update_from_elsewhere` boolean describes the same policy the service uses:
remote updates are not allowed with `confirm_module_control`, `routine_actions:
prompt`, or enforced operator prompts, or when the service cannot read the
settings. It is not a verdict about a particular plan or its approval.

Send `{"op":"computer.notes","part":"example"}` for the cached notes of an
update row by its id. The response carries `op: "computer.notes"`, `part`,
`from` (which can be null), `to`, and the same optional `changelog` and
`changelog_in` fields as `updates.status`. SDKs omit `op` from the returned
object. Follow `changelog_in` to the row that carries shared notes. The JSON
answer fits in 256 KiB: the oldest entries (including their translations) are
omitted first, and then `changelog.earlier_missing` is true. If there is no
such update row, the daemon returns `no_update`: “There's nothing to update
for this part.” Asking doesn't run another update check.

### A copied computer

`server.describe` and a module's hello answer advertise `machine-copy/v1`. The service remembers the
computer in `machine-id.system` beside `machine-id`. It keeps a SHA-256
fingerprint scoped to the installation's machine id, never the raw system id.
`server.describe` can report this fingerprint as `system` and both decision
times (Unix milliseconds): `counts_since_ms` advances with every `finish`,
even if the clock went back; `counts_again_ms` is the time of the last `finish`
decided while this computer was `replaced`. The latter stays unchanged on a
later `copied` decision. Both are absent before anyone decides; `counts_again_ms`
is absent until a replaced computer takes its place back. None of these facts
is an authority for trusting a caller. The machine operations do not
depend on the approved settings store.

`machine.status` reports one of these open words; readers must allow new ones:

| `state` | Meaning |
| --- | --- |
| `ok` | No computer hold, either because the saved computer matches or because there is no usable saved fingerprint. |
| `copied` | The current fingerprint differs from the saved one. All modules are held. |
| `replaced` | The account said another computer took this computer's place. All modules are held. |
| `needs_sign_in` | The person chose to use this computer again after a same-key replacement. Only the Credential Vault and Connected Devices may run until the account hears that choice. |
| `unknown` | No usable system identity: in a container, or on a Linux computer whose machine id lasts only until the next start. No computer hold. |

All six operations are requests on channel 0. A reply repeats `op`.

| Operation | Who can call it | Reply and effect |
| --- | --- | --- |
| `machine.status` | Any authenticated local client or module | `state`, `machine_id`, and optional `system`, `counts_since_ms`, `counts_again_ms`, `pending` and `replaced`. `replaced` contains `at_ms` and `same_key`. |
| `machine.begin {decision}` | A direct caller on the same-user local endpoint, outside any module's processes | In `copied` or `replaced`, asks "Verify it's you" on this computer at every safety level. On yes, `replaces_old` records and returns `pending: {decision, at_ms, step: "vault"}`. The same pending vault decision can be read again without another question. `keep_both` writes nothing and its reply has no `pending`. |
| `machine.finish` | Same as `machine.begin` | With a pending vault step, stores this computer's fingerprint and the new decision times and changes the step to `account` in one write. After a decision made in `replaced` with `same_key: true`, it keeps `replaced` and starts only the enabled parts needed for sign-in. Otherwise it removes `replaced` and starts all enabled parts. Settings recovery and restore holds still apply. |
| `machine.drop` | Same as `machine.begin` | Removes a pending vault step, if present, without releasing the hold. In `needs_sign_in`, removes the account step and stops the sign-in parts, returning to `replaced` without changing the decision times. |
| `machine.account_told {counts_since_ms}` | The reserved Connected Devices module's registered connection (`reserved:callosum`) | Removes the pending account step when the timestamp matches. In `needs_sign_in`, it also removes `replaced` in the same write, answers, and then starts the rest of the enabled modules. A repeat with the same timestamp after the release starts nothing. |
| `machine.replaced {at_ms, same_key}` | Same as `machine.account_told` | Records the replacement, holds all modules and drains them, answering the calling module before draining it last. `same_key` says whether the other installation uses the same key. In `needs_sign_in`, a notice at or before `counts_since_ms` is refused without stopping anything; a newer one also drops the pending account step. Otherwise the same or an older already-recorded replacement is acknowledged without change. |

No or no answer to the question uses the usual operator confirmation refusals
and changes nothing. `machine_not_copied` means this installation did not need
the `begin` decision. `machine_state_changed` means a different vault decision
is already pending, `finish` had no vault step, the account timestamp does not
match, or this computer's `counts_since_ms` is newer than `replaced.at_ms`.
`machine_use_again_not_yet` answers `begin` for `replaces_old` and `finish` where
`replaced` is present: released services don't let a replaced computer be used
again yet, because its modules would delete its Fonsos and chats. They also
discard such a pending decision when they start.
`machine_sender_not_allowed` names an unauthorized caller;
`invalid_control_body` names a malformed request. `machine_unavailable` means
the service could not use the fingerprint record or could not stop every
module after a replacement was recorded.

Where the service allows it, a decision after replacement advances `counts_since_ms` past the reported
`replaced.at_ms`, even when that is ahead of the local clock. The person can
take back the computer with either value of `same_key`; with a different key,
the question warns them to remove the replacement from their account first.

What a module does with its own data after a computer is used again depends on
`same_key`, which Connected Devices passes on (`callosum.replacement_read` and
`callosum.replacement_watch`). Don't infer it from a missing name or from clocks.

- **`same_key: true`: the computer takes its own place back.** It has the machine
  id, the device key and the hub membership that it had before. A module keeps
  its data and ends whatever it held back. It then catches up with the hub from
  its own last position. The copy wrote under the same machine id in the
  meantime, so records of this computer that the module never wrote are expected
  and apply like any other. A module takes over the hub's counts before it writes.
- **Any other replacement: the computer comes back as a new one.** Its former
  Fonsos belong to the computer that replaced it. What is local, such as folders
  and approvals for a project, stays and applies again once the project is known.

In neither case has anybody deleted a Fonso. A module never makes a deletion or a
retirement out of a replacement, because other modules act on it for good: they
delete chats and revoke automations. It deletes only what a person asked to have
deleted, or what the hub's log says was.

The computer hold comes before a restore hold: `supervisor.list` reports
`stopped.code` of `copied_computer`, `replaced_computer` or `computer_needs_sign_in`
for the parts that are held; `catalog.list` reports `stopped` and not ready.
`route.open` answers `target_unavailable`,
the same hold code in `detail.reason`, a cause, and `expected_back: false`.
The service itself remains available and does not drop the hold on restart
or a service update. In `needs_sign_in`, a service update brings back the two
sign-in parts without starting the rest. An app lets [`ck`](ck-json.md#ckmachineeventv1) make the choice
instead of calling `machine.begin` and `machine.finish` itself, because the vault has
to open here between the two. See [the recorded samples](../vectors/machine-copy-v1/README.md).

### Restore runs

Released versions don't offer restores yet: the service neither lists nor answers
these calls, and `ck` refuses `ck restore`. This section says how they work in a
build that has them. There, `server.describe` advertises `restore-run/v1`. A restore plan is one
`cortexkit.restore-plan/v1` document, at most 256 KiB of RFC 8785 canonical JSON.
`restore.source {backup}` takes the five members of `plan.backup` and returns
`{op, this_computer, lost?, joined}`. The service uses a report for that exact
backup, not the newest one, and identifies the account entry by fingerprint
alone. A missing or ambiguous fingerprint finds no entry. The entry for this
computer's current key never leaves the account.

Only Backup and Restore sends `restore.backup_seen`, before answering about
that backup. Only Connected Devices sends `restore.computers_seen`, after
registration and when the signed list changes. Both report on their own module
connection. The reports are kept in memory only. If Connected Devices is not
configured or is switched off, the service uses an empty account list; when the
module is enabled but has not reported yet, it refuses with `plan_not_confirmed`.

`restore.begin {plan}` checks the plan against the installed programs, the
signed release index and the facts that `restore.source` returns. The service
uses the reported date, name and account entry for the question, not the values
from the plan. If the machine ID is confirmed but neither the facts nor the plan
name an account entry, `plan.lost.name` may carry the backup list's display name.
It is not used in the restore question and never identifies a computer to remove.
`ck restore` shows the name itself, in its plan and right above the question.
On a yes the service checks again before committing the plan, then replies
`{run, plan_sha256}`. If the facts cannot be confirmed, the reply is
`plan_not_confirmed` and no run is recorded. The
digest names the exact canonical plan bytes. The `what` in both `comes_back`
and `lost_here` is an open word; readers keep those they don't recognize.
A no is `operator_declined` and
leaves no run. `plan_not_genuine` means the plan and the signed release differ;
`update_first` lists modules that are not at the release in the signed index.

When the person has said yes, the service starts the worker of `ck` and tells it
each step. Nothing but the service knows the order: the worker does what
`restore.next` says and reports it with `restore.done`. It's started after a
begin, a resume and an undo, after a restart of the service, and again when a
worker ended without finishing. Three workers in a row that finish no step stop
the run with `continue_no_progress`.

Check `restore.status` before continuing, or use `ck restore --status [<run>]`
to see the restore from a terminal. If the run can continue and its causes
include `needs_recovery_key` or `recovery_key_wrong`, `ck restore --continue <run>`
asks for the key in a terminal before calling `restore.resume`. The worker may
need it on its first step. A terminal following a new or continued restore also
asks when the restore stops for the key. If the key isn't supplied, `ck` does
not resume the run.

The vault's part of a backup can open with an earlier recovery key than the
account's present one. The vault's step then ends with the cause
`recovery_key_earlier`. Its value `needs_key_id` has the ID of that key, unless
the backup doesn't say it. In a terminal, `ck` asks for the 24 words of that key
when a run that it follows ends with this cause, and before it continues such a run. Enter on an empty line and a yes let the restore go on
without the sign-ins and keys, which leaves the to-do `restore_earlier_recovery_key`.
A vault that has restarted since its step can't take either answer. `ck` then
resumes the run once, so that the step runs again, and asks again. Without a
terminal, `ck` neither asks nor resumes: the run stays as it is.
An app can [give `ck` the answer on standard input](ck-json.md#restore-keys)
and then resume the run itself.

| Call | Who | What |
|---|---|---|
| `restore.source {backup}` | operator | reads the service's facts for one backup without asking the person |
| `restore.begin {plan}` | operator | asks the person, keeps the plan, starts the worker |
| `restore.resume {run}` | operator | goes on with the same plan after a stop or a partial end |
| `restore.undo {run}` | operator | asks the person, then takes the restored data back |
| `restore.stop {run}` | operator | stops after the part that is being worked on |
| `restore.dismiss {run}` | operator | puts a run and its to-do list away |
| `restore.drive {run, secret, journal_rows}` | worker | takes the run for this connection |
| `restore.next {run}` | driver | says what to do now |
| `restore.progress {run, opening, done?, total?, what?}` | driver | says that work goes on; replies `{stop}` |
| `restore.done {run, opening, result, journal_rows, sentence?}` | driver | closes an opening and acknowledges the journal length |
| `restore.todo_add {run, rows}` | driver | adds rows to the to-do list |

An operator is a direct local client that isn't a module, such as `ck` or an app.

The service writes a new 32-byte random secret in hex as one line to each
worker's standard input. Only that worker can drive the run with its secret;
otherwise `restore.drive` returns `restore_sender_not_allowed`. The worker
can reconnect as long as it lives. One connection drives a run at a time:
another connection from the same worker gets `restore_running` until the first
closes. Other driver calls without the binding return `not_the_driver`.

`restore.drive` replies `{run, plan, plan_sha256, undoing, installed_check}`.
With `record_lost: true`, the worker's journal has fewer complete rows than a
previous `restore.done` acknowledged. The service remembers the loss across
worker or service restarts. Affected modules can't be taken back from that
journal, and stay held.

`restore.next` replies one of these, and the same one again until its opening is
closed:

- `{"do":"step","step":{opening, module, phase, attempt, how?, folder?, undo?,
  undo_exists?, document_sha256?, storage?}}`
- `{"do":"ready","opening":N}`: ask Backup and Restore to get the backup ready.
  It comes before the first `remove_lost` or `prepare` of each driver, and never
  when nothing is left to download. A module sees no step meanwhile. A refusal
  stops the run.
- `{"do":"wait","ms":250,"why":"stopping"}`: the service is still stopping modules.
- `{"do":"end","outcome":"done"|"partial"|"stopped"|"undone"}`: the run has ended.

Each opening has a number that counts up in the run. `result` is
`{"status":"done"}` or `{"status":"refused","code":"…","values":{…},"causes":[…]}`.
On a refusal the request may also carry `sentence`, the part's own words. The
service keeps at most 600 characters as one trimmed paragraph without control
characters, and omits it if nothing is left.
`values` are optional facts of at most 4 KiB. `causes` say why; without them the
code is the module's own. Repeating the last `done` with the same result changes
nothing. Another result, or an older opening, is `step_finished`.

The order is `here` for each module, `remove_lost` if the plan requires it,
then `prepare` and `check` of each part whose signed `restore` declaration has
`"check_first": true` and that has something to place, in plan order. If either
of those steps is refused, the whole run stops and the held parts start as they
were; no parts or settings are placed. After these early checks, the remaining
modules are prepared, `settings` is applied if the plan requires it, then `check`,
`place` and `start` for one module after the other. `remove_lost` and `settings`
use those words as `module` and `place` as `phase`, with no folders. Before the
first `here` the service stops every module whose data is exchanged while it is
stopped, also those that the backup has nothing for. Opening `start` lets a
module go and starts it. A module that was switched off before gets no `start`:
it stays off and takes its data over when the person switches it on. A module
with `how: "running"` has nothing after `place`, and `how: "nothing"` no steps.
The service creates the empty private `undo/<module>` folder and records its
identity before it opens `check`, and a new one before each `place`. The worker
puts old folders under `whole/`, old entries under `entries/`, and anything taken
back under `taken-back/`. The `restored.json` that a copied module finds at its
first start names the one of the first two that holds its old data as `undo`.
When a module that `ck` copies had taken the restored data over and is then undone,
its old folder gets an `undone.json` (format in `cortexkit-restore`), so that the
module doesn't catch up work that the restored data may have done already.
Before a module's placement or undo is available, the service records the
opening, syncs its entry in the private `restores/unfinished.json`, then
confirms the opening. The file keeps the module stopped if the approved
restore record is lost. After a successful placement or undo is committed,
the service clears the entry. If the file itself can't be read, no restore
starts and the refusal names the file; modules run and updates go on.

What follows a refusal or a lost driver:

- A refused `place` or `start` of a stopped module gives `undo` for it next. It's
  then left out, with every module that comes `after` it, and stays held.
- A refused `here` or a refused `ready` stops the run.
- When a new driver takes the run over, the service closes an open step with
  `interrupted`. The same phase comes again. A `place` of a stopped module is
  undone first and tried once more; the second time counts as a refusal. A
  resume starts that count again.

`restore.stop` lets the step that is open finish, or end by itself with the code
`stopped`. After five minutes without closing the step, the service ends the
worker and starts a replacement if the interrupted exchange needs taking back.
Modules with half a restore stay held. If a run stops while being taken back,
`restore.resume` and `restore.undo` both continue the undo without asking again.
When a replacement worker is waiting for a module's earlier command to finish,
the current run's `summary` says so. The driver reports this wait using
`what: "waiting_for_restore_command"` in `restore.progress`.
Status has `blocks_update: true` while the run is active or holds half-placed
data. When an earlier run still offers Undo, `prior_undo_confirmed_at_ms` names
when it was confirmed.

`restore.undo` is offered for a stopped, partial, expired or finished run that
has something to take back. The question names the computer and the time of the
restore, and says that what was done with the restored data since is taken back,
too. A yes is kept before any module stops, so nobody is asked twice, also after
a restart of the service. The settings come first, then the modules in reverse
order. An undo that is refused stops the run, and it can be asked for again. A
module with `how: "running"` keeps its data, and `lost_removed` stays true.

Only one run at a time runs or holds modules. `restore.begin`, `restore.resume`
and `restore.undo` refuse with `restore_open` otherwise, before the question and
again when the yes is kept. The same answer comes while another question is open.
When a run places its first data, the runs before it can't be taken back any more.

What a restore replaced is kept for 30 days from its end, and a finished run can
be taken back that long. Dismissing a finished run ends that, and its folders go
after a day, unless the question had named a store that nobody could read. The
service remembers these folders by volume and file id. The clean-up deletes only
those, follows no link and enters no other mount. It leaves everything else and
writes a line to the log.

Direct clients and modules (on their own channel, and on a further connection
that they opened with a claim) can send `restore.active`, `restore.run {run}` and `restore.formats` on channel 0.
`restore.active` returns `{op, run?, half_placed, waiting}`. `half_placed` lists the modules whose
data a restore or its undo has begun to replace and not finished, in byte order. It has
them without a `run` too, for example after a stopped restore, until the module is back or
as before; a module that is only held, with its data untouched, isn't in it. A module is
also listed if the service has lost the record of its restore and only the mark of the
placement is left. If that mark can't be read, the answer is the refusal
`restore_unavailable`. Backup and Restore leaves the folder of a listed module unread. A
service before 0.25.68 sends no `half_placed`. `waiting` lists, in the same order and also
without a `run`, the modules that an unfinished restore still has to bring back, with
their data as it was, as soon as it has replaced the data of any module. They belong to
another state of this computer than the modules that are back already, so a backup of both
together would be a mixture. A module whose restore was refused stays listed while its old
data is there. `settings` stands for CortexKit's own settings while the restore's settings
step is still ahead or taken back. No name is in both lists. `waiting` is empty once the restore is finished,
undone, dismissed or expired, which is a week after it stopped. A
service before 0.25.83 sends no `waiting`. `restore.run` returns
`{op, run, state, confirmed_at_ms?, plan_sha256?, plan?, step?, finished}`, with `step`
in the form `{module, phase, folder?, undo?, document_sha256?, storage?}`.
When present, `storage` is the module's `HELLO_ACK` descriptor:
`{module_id, storage_namespace:"default", isolation:{kind:"module"}, backend:{backend:"sqlite",path}}`.
It is omitted for `settings` and `remove_lost`, or when central storage is not
configured. Only `running`
has an open step. `finished` lists closed steps in closure order as
`{module, phase, status, code?, counts}` with `status` either `done` or `refused`.
`counts` is always present. At most one result for a module and phase counts.
Opening a step again, taking its data back, or a resume after a refusal sets
`counts: false` on the results that no longer hold. No row is removed.
If the service exits after committing a result but before the caller gets its
reply, the result stays in this list. Only `running`
allows a module to act, and only in its own step: the other states are
`finished`, `stopped` and `expired`. A registered module not named in the plan
gets `not_in_plan`, subject to the exceptions below. The registered Backup and Restore module reads
the whole reply, including the step for any module, so it can fill that
module's private folder with its backup entries and restore document.
The registered Credential Vault (`claustrum`) can read the confirmed plan of
a running restore even without a row, including before the first step. It
uses the plan and its hash to supply the key for that backup. The Credential
Vault sees only its own `step` and `finished` rows.
`restore.formats` returns `{op, modules}`, with rows
`{module, version, stores, formats}` from the installed releases.
While the `remove_lost` step is open, `callosum`, `entorhinal`, `account` and
`engram` can read that step and the confirmed plan even without a row, so
each can identify the account entry it is allowed to remove.

Only the registered Backup and Restore module can send
`restore.backup_ready {run, manifest_id, commit_hash}` or
`restore.prepared {run, module, folder, document_sha256}`. Until the former
matches the confirmed backup, the driver's `done` for `ready` is refused with
`backup_not_ready`. The latter ties a prepared folder to the
document it contains. Folders are private and inside `restores/<run>/`.

When the service can't read its record, `restore.status` is refused with
`restore_unavailable` and `detail: {"blocks_update": bool}`. `true` says that a
module's data is half restored, so nothing may change its program. With `false`,
an update or Setup may go on: it can be what repairs the service.

`restore.status` returns `{op, run?, recent, todo?}`:

- `run` is the running restore, or the newest one that still needs a decision.
  It carries `run`, `state`, `lost: {name, this_computer}`, `started_at_ms`,
  `confirmed_at_ms`, `ended_at_ms?`, `expires_at_ms`, `step?: {phase, module?}`,
  `changed`, `lost_removed`, `alive`, `can`, `modules`, `causes`, `sentence?`, `summary?` and
  `backup_made_at_ms?` (since 0.82.2). The last one is the time of the backup that the
  person confirmed. Use it to name the backup when `lost` has no name; without it,
  say no day. It isn't `started_at_ms`, which is when the restore began.
  Its display state is `running`, `stopped`, `partial`, `done`, `undone` or
  `expired`. `changed` and `lost_removed` are facts from the service's record;
  use them to say what has changed. `alive` says that a driver is
  connected. A running restore without one was cut off and can continue.
  Offer only the actions named in `can`: `stop` calls `restore.stop`,
  `try_again` calls `restore.resume`, `undo` calls `restore.undo` and
  `dismiss` calls `restore.dismiss`. The last one releases any remaining held
  modules, leaves a short row in `recent`, and puts away the to-do list.
  A finished run with a to-do list can also be dismissed.
- `modules` has rows `{module, state, done_bytes?, total_bytes?, causes?, sentence?}` in
  plan order. States are `waiting`, `held`, `preparing`, `prepared`, `placing`,
  `back`, `left_out` and `as_before`. Bytes are the numbers of the
  last `restore.progress` of this driver. `causes` of a module are those of its
  refusal; `causes` of the run concern the run as a whole. A cause has `code`,
  `group`, and optionally `module`, `values` and `started`. The optional `sentence`
  is the part's own explanation; it also appears on the run if the refusal stopped
  the whole run. `summary` is a
  plain sentence for readers that don't use causes. While a released part has
  not answered for a minute, it names the part and says how long CortexKit waits.
  While a restore is waiting for Credential Vault to open, the run has
  `notice: "waiting_for_vault"` and `summary` says what to do. It goes on by
  itself when the vault opens; taking a restore back does not wait for the vault.
- `recent` is the newest ten ended runs, newest first. Each row has `run`,
  `state`, `lost: {name}`, `started_at_ms`, `ended_at_ms`, `changed` and
  `lost_removed`, and `backup_made_at_ms` while the service still keeps the whole run. No row in status or watch includes a plan or the raw log.
- `todo` is `{run, rows}` with rows `{id, module, code, group, values, done, sentence?}`.
  Confirming a new restore puts the list of the earlier one away.
  The code, group and typed values follow the same rules as causes; a row
  belongs to a module of the plan, or to `ck`, the command-line program. Each row must carry a valid group.
  `sentence` can give the part's own words for what to do next. Part commands
  give them in `todo_sentences`, keyed by code alongside the `todo` list. The
  driver sends them as `sentence` on the corresponding rows of `restore.todo_add`.
  The rows of `ck` are listed in `causes-ck.json`; `remove_lost_computer`
  (`sign_in`, no values) comes when the backup doesn't say which computer it came
  from, so that nothing could remove that computer from the account. It leads to
  the account's computers, and the person marks it. A client can
  mark a row with `restore.todo {id, done}`. The registered Connected Devices
  module can call `restore.status`, `restore.watch` and `restore.todo` for
  paired phones, including marking any row. Every other registered module can
  call only `restore.todo {run, code, done}`: it marks its own rows of that run with that
  code, for example
  when the person has done there what the row asks for. Without such a row the
  answer is `run_unknown`, also after the list was put away. Then there is nothing
  left to mark.

`restore.watch` sends a channel-0 `STREAM_DATA` snapshot
`{"kind":"status","status":{…}}` immediately, with the same fields as
`restore.status` except `op`. If an undo just ended, the watch can wait up to 15
seconds for the service to let the parts go before sending that result. A change of the record and new
progress wake the watch; it never polls. Cancel with channel-0 `CANCEL` as for update
watches. Readers skip unknown members and preserve unknown display words.

Other successful mutations reply `{op}`. Refusals use the standard error
body with `code`, `message` and, where useful, facts in `detail`. A route to a
held module is refused with `target_unavailable` and
`detail: {"reason":"restoring","expected_back":false}`; the catalog and
`supervisor.list` report `restoring`.

See the recorded [restore samples](../vectors/restore-run-v1/README.md).

### Signing key list

CortexKit signs what a program accepts from its servers, such as the model
catalog, the versions of other harnesses and the key of an account. A signed list
names the keys that count for each purpose, so a key can be replaced or withdrawn
without a new version of every program. `cortexkit.io` serves it at
`/.well-known/cortexkit-keys.json`. The daemon keeps the newest one that it has
seen in `<data folder>/trust/fleet-root-1/` and asks for a newer one after each
[update check](#update-checks).

`ck` checks a release list against active `release-index` keys. It reads the
stored list locally, or uses its built-in list if none can be read and verified.
It asks for a newer key list once only if neither release signature verifies.
A failed refresh does not change the usual signature refusal or stop a release
list that already verifies. During the compatibility wait described below,
`ck` uses its built-in list without writing a store.

When recognizing installed programs from kept release lists, the daemon uses
the installation's verified key list without waiting for the network. A
retired release key can still prove a kept list; a compromised key cannot.
A program that is already running or already approved is not stopped when a
key is marked compromised, but no program is newly recognized from a list
signed only by that key. `ck upgrade` replaces installed programs with versions
from a release list signed by an active key.

`trust.keys_get` returns that list. The daemon only
delivers it: the caller verifies the signature itself before it uses a key, with
the root key that it has built in (`cortexkit-trust`). It
serves clients and [modules](#5-module-requests-to-the-daemon) with the same
request and the same reply:

```json
{"op":"trust.keys_get"}
{"op":"trust.keys_get","envelope":"<signed list>","source":"local"}
{"op":"trust.keys_get","refresh":true}
{"op":"trust.keys_get","envelope":"<signed list>","refresh":"advanced"}
```

`envelope` holds the exact text of the signed list, or `null` if none is stored.
Then go by the keys that you have built in. No list is stored while Third-Party
Harnesses 0.1.0 is installed: once the list's folder exists, that version accepts
no list of harness versions any more. The first list comes when the module has
been updated.
A reply without a refresh has `source: "local"`. A reply to a refresh has the
outcome in `refresh`:

| `refresh` | Meaning |
| --- | --- |
| `advanced` | The daemon got a newer list and stored it. |
| `unchanged` | The stored list is the newest, or the daemon asked less than a minute ago. |
| `failed` | The daemon couldn't get or verify a list. `envelope` can still hold the older one. Don't approve anything new with it. |

Who may do what:

| Caller | Stored list | Refresh |
| --- | --- | --- |
| Any client that the daemon has authenticated, also a connection that a module opened with a `self`, `helper` or `relay` claim | yes | no: `operator_carrier_required` |
| The desktop app, on a connection with a current `operator_app` mark for `alfonso-desktop` | yes | yes |
| A registered module, unless it runs under another module's ID prefix | yes | yes |

Refreshes that run at the same time share one request to the internet, whoever
asked. After it ends, the daemon doesn't ask again for 60 seconds. A refresh in
that time returns the stored list with `unchanged`, or `failed` if the last
request failed. A refresh can take 30 seconds and doesn't hold up other requests.

`busy` means that another program holds the store at the moment; try again.
`local_state_damaged` means that the stored list can't be verified. The next
refresh replaces it with the server's, unless that one is older than what the
damaged files still say.

Daemons serve the operation from core 0.25.55 on. An older one, and one that keeps
no list, doesn't name it to a client in `subc_ops` and answers `unknown_control_op`,
as for any operation that it doesn't know. Samples are in
[`trust-keys-get-v1`](../vectors/trust-keys-get-v1/README.md). Tests:
`key_list_refresh_is_only_for_the_desktop_app` (`crates/subc-daemon/src/control/key_list_tests.rs`),
`key_list_answers_clients_with_the_modules_bytes` (`crates/subc-daemon/src/control/key_list_tests.rs`),
`concurrent_refreshes_share_one_advance_and_immediate_repeats_are_throttled` (`crates/subc-core/src/setup/key_list/tests.rs`),
`a_first_list_waits_until_third_party_harnesses_can_read_it` (`crates/subc-core/src/setup/key_list/tests.rs`) and
`every_check_asks_for_newer_signing_keys_whatever_it_found` (`crates/subc-daemon/src/updates/tests/process.rs`).

### Module-control approval

When `confirm_module_control` is `true`, `supervisor.restart`,
`supervisor.set_enabled` (in either direction), `supervisor.stop_for_update`,
`supervisor.swap`,
`supervisor.reload`, and applying either form of rescan require an interactive
approval or a grant on the calling connection. Neither rescan preview
needs approval. Other privilege and admission checks still apply; a grant does
not let a stamped daemon apply a rescan.

`{"op":"supervisor.authorize_module_control"}` is a standalone client request,
not listed in `subc_ops`. The reply carries the same `op` and `required: false`
without a prompt if the setting is off. If it is on, the daemon prompts even
if the connection already has a grant. Success returns `required: true` and
`expires_in_ms`, the remaining grant lifetime at reply time. The grant covers
only module-control operations on this connection, until it closes or 30
minutes pass from approval, whichever comes first. Each covered operation
records `operator_confirm_audit` with reason `module_control_approval` and the
approval id. `operator_declined` and `operator_presence_unavailable` clear any
grant for the connection. An app shortcut cannot answer this check; an operator
review on an eligible Desktop or paired device can.

### Catalog state

Each entry carries a `state`: `running`, `starting`, `restarting`, `stopped`,
`disabled`, or `failed` (the module used up its crash budget, or the daemon
refuses to manage it). Treat an unknown state as not running. Older daemons
omit `state` and list only registered modules. A module running without a
configuration entry remains visible while registered.

`configured_enabled` is the module's `enabled` value in the daemon's settings
file, not its runtime enabled flag. `false` means the module is turned off in
settings. `true` with state `disabled` means it was stopped at runtime (for
example by `ck module stop`), rather than disabled in settings, and is expected
to come back. Readers must treat an absent `configured_enabled` as unknown:
older daemons omit it, as do rows for modules without a configured entry.

| Supervisor state | Catalog state |
| --- | --- |
| Starting or Running | `running` once the registration is published. Before publication, `starting`, or `restarting` for a replacement. |
| Unresponsive | `running` while registered; without a registration, the same startup rule as Starting or Running. Health is reported separately. |
| Restarting or draining to replace | `restarting` until the replacement publishes its registration. |
| Draining for stop, disable, or shutdown | `running` while registered, then `stopped` or `disabled`. |
| Stopped, Disabled, Failed | `running` if a registration is still published (for example, from a manually launched module); otherwise `stopped`, `disabled`, or `failed`, respectively. |

When a module doesn't end within its drain limit, the daemon kills it and waits
until its process has ended, without a limit, because it owns that process. The
module stays `draining` all that time. The daemon logs a warning once a minute
with `module_id`, `pid` and `waited_secs`.

During a restart the installed entry stays in the catalog; it is not removed
and re-added. An overlapping swap reads `restarting` while the replacement is
warming and `running` after promotion, even though routes may still go to the
incumbent during the swap.

`ready` reflects the module's lifecycle and whether it has finished warming.
It is always `false` for a module that is not running. `not_ready` explains why
a running module is warming; it is absent otherwise. A draining or
unresponsive module is not ready even while registered. A daemon-wide drain or
shutdown can still refuse new binds to a ready module. Being listed does not
change `route.open` admission.

The [`catalog-state-v1` vectors](../vectors/catalog-state-v1/) record the same
module before, during, and after a replacement drain. They show that a
`restarting` entry may still accept routes before cutoff, the `module_warming`
refusal after the old registration is gone, and the opening and advancing
`catalog.watch` pushes.

#### Is the list complete?

A module can be missing from the list for two reasons: it isn't set up on this
computer, or the daemon hasn't listed it yet. The boolean `catalog_complete` in
every `catalog.list` reply tells them apart:

- `true`: every module that the daemon's current settings name is listed, and
  none is being added or removed.
- `false`: the list may still change. This is so while the daemon starts, until
  it has listed the last module in its settings, also when it starts again in
  place and takes over running modules. It is so again while the settings are
  read again and modules are removed or added, from the first removal to the
  last addition.

If the module that you look for isn't listed:

| `catalog_complete` | Meaning | What to do |
| --- | --- | --- |
| `true` | The module isn't set up here. | Rely on it. |
| `false` | Not known yet. | Ask again, for example after the next `catalog.watch` push. |
| absent | An older daemon that doesn't say. | Treat it as unknown, never as "not set up". |

Always use the value with the rows of the same reply. A reply narrowed with
`module_id` carries the value of the whole list. When the value changes, the
catalog generation rises and `catalog.watch` pushes, so a reader that saw
`false` learns when to look again.

`true` doesn't mean that the modules run: stopped, disabled and failed modules
are listed too. If the daemon refuses to manage a module that its settings name,
the module is listed as `failed`, so it doesn't look as if it weren't set up. If
reading the settings again ends with an error, the value stays `false` until the
listed modules match the settings, usually after the next successful try. The
value is also `false` if the daemon can't read its approved settings. Children
configured with `protocol: "none"` aren't listed and don't count.

The [`catalog-complete-v1` vectors](../vectors/catalog-complete-v1/) record the
reply during a start, when it is complete, while a module is replaced, and
without a Message Bus.

#### Modules that are not running

A module that is not running shows its last accepted manifest, retained across
daemon restarts. The private `catalog-manifests.json` file in the daemon's data
directory has a 4 MiB limit per record and a 16 MiB limit for the file. At the
file limit, the daemon discards older probe records first and then older
registrations, keeping the newest record. The daemon writes the file about a
second after a declaration changed, so that several changes share one write, and
before it stops or hands over to a new version. A module that registers again
with the same declaration causes no write. For an installed module that has
never registered, the daemon uses the program's `--manifest` probe. While no
declaration is available, or if
the probe fails, the entry contains the configured `module_id`, `state`,
`ready: false`, and empty `roles` and `control_ops` arrays. Removing the module
from configuration removes its installed entry and deletes the stored manifest.
The probe runs with a time and output limit, and with an environment deliberately
narrower than a real launch's. It receives only basic home, path and temporary
directory variables (including `XDG_DATA_HOME`, `XDG_RUNTIME_DIR` and
`XDG_CONFIG_HOME`), not the daemon's secrets or the module's registration
channel. It does not grant route or launch authority.

An entry that is not running omits `incarnation`, `spawn`, `first_party`,
`origin`, `effective_declarations_digest`, and `effective_declarations`.
`nonce_verified` is false and omitted on the wire. For running entries,
`nonce_verified: true` marks a HELLO bound to supervised code by a private
registration channel, a claim for a reserved module ID prefix, or a launch
nonce.

For the declared fields, see [The manifest](module-surface.md#31-the-manifest).
If the manifest omits `display_name`, apps fall back to `module_id`. The
`operation_titles`, `operation_groups`, and `operation_requires` maps are
omitted when empty; apps fall back to an operation's name when it has no title.
The optional `confirm_operations` and `routine_operations` lists are omitted
when absent or dropped from the decoded manifest.
`rich_ui` is opaque and fixed for the registration's lifetime.

### What a module declares about chats

`hooks` in a `catalog.list` entry is what the module declares that it does in
chats, for running modules and for those that aren't. The author's side and the
members are in [module-surface.md](module-surface.md#32-what-a-module-does-in-chats).
The member has three forms:

| `hooks` | Meaning | What a reader does |
| --- | --- | --- |
| absent | The module declared nothing, or the daemon predates the member. | The module takes no part in chats. |
| a list | As the module declared it. Entries with an unknown hook, name or member are served as they stand. | Ask the person about it. Don't use an entry that you don't fully understand. |
| `{"malformed": "<reason>"}` | The module declared something that can't be read. | Leave the module out, and say that its declaration can't be read. |

A malformed list has its own form in the same member, so that no reader takes
the module for one that declared nothing. The reason is a short English
text such as `hooks[1].tools must not be empty; leave it out for every tool`. It
names the place and the rule, and the daemon's log has the same text. It is for
people: show it, don't parse it.

The daemon checks the shape, but it doesn't interpret the list and grants nothing
because of it. A registration with another list raises the catalog generation,
so `catalog.watch` pushes and a reader compares again. An entry that isn't
running shows the module's last registration, also after a daemon restart, or
what its program answers to `--manifest` if it never registered. A manifest
that an older daemon stored has no `hooks` until the module registers again.

`hooks` is in none of the `*_declarations_digest` members. Those cover the
provider-owned entries that a grant for a paired device is checked against. A
reader that wants to know whether an allowed list is still the same compares the
list itself.

In Rust, `ModuleHooks::entries()` returns the entries or the reason. In
TypeScript, `readCatalogHooks(entry)` returns `undeclared`, `declared` or
`malformed`. The Swift client doesn't read the member.

### Provider declarations for paired devices

A module's HELLO `provider_declarations` contains its requested provider-owned
objects. The daemon publishes that requested set as the effective set only when
the entry is spawn-bound (`nonce_verified: true`) and HELLO explicitly declares
`hosts_third_party_code: false`. If either condition is missing, the effective
set is the set the configuration gate approved. The requested and approved sets
keep their meanings: the set the module declared in its HELLO, and the set
approved through configuration.

A spawn-bound entry carries `effective_declarations_digest` in `catalog.list`.
Only a read filtered by `module_id` also returns the whole `effective_declarations`
set. A non-spawn-bound entry can return the approved set on a filtered read but
does not carry an effective digest. A new registration advances `catalog.watch`,
including after a disconnect or a respawn that changes the effective set.

A paired-device consumer such as Callosum grants from `effective_declarations`
only after it verifies proof that a supported release build established the
paired session, such as App Attest for a released iPhone app. The daemon does not
verify that proof. Before dispatching a call based on such a grant, the consumer
checks that the `route.open` reply's `target` matches
the catalog entry's daemon incarnation, spawn and `effective_declarations_digest`.
The digest covers the set, not the spawn identity: a respawn with the same set
has the same digest but a different spawn. Do not substitute the target's
`approved_declarations_digest` or the catalog's `first_party` flag for this check.
Prefix children can have an effective set and digest in the catalog, but their
`route.open` target carries neither a spawn identity nor an effective digest, so
their declarations are not usable for device grants.

### Module settings

The additive `config.settings/v1` capability serves `config.modules`,
`config.schema`, `config.show` and `config.watch` to authorized local settings
readers without prompting. `config.show` returns approved effective values and
layer documents on a stamped install; unstamped reads identify live, unreviewed
file settings as generation zero. `sources` maps JSON pointers to the layers
that supplied effective leaves and empty objects (never the root), treating opaque
values and vault references as whole values. Dynamic map keys carry their own
source pointers instead of being sourced as a whole like arrays and opaque JSON
settings. An empty object's source is the highest
layer that supplied it, counting a materialized schema member default as `default`;
these entries are for display only and do not enter digests.
The `config.settings.projects/v1` capability
adds workspace and project settings. These operations remain on channel 0 with
their existing admission checks; a `project_id` selects settings, not caller authority.

They are answered on a connection whose owner the service observed, which is any
local connection of the same account. A module can also send `config.status`,
`config.modules`, `config.schema`, `config.show` and `config.watch` on the channel
that it inherited at its start, from the service of core 0.25.48 on, and
`config.safety_levels` from 0.25.49 on. Older ones answer
`owner_required` there; a module that has to work with them opens a connection of its
own for these questions. Every other `config.*` operation of this kind stays refused on
that channel.

`daemon` is the built-in settings id for the live settings of the CortexKit
service in `daemon.jsonc`.
It is listed by `config.modules` and can be read and edited like other settings,
but it has no declaring connection or pending delivery. External declarations
of this id are refused with `reserved_module`. It is not the `subc.jsonc`
configuration file or its policy target `subc`.

On a stamped install (after a person approves a configuration stamp),
`config.get` normally serves the approved active and
deliverable pending views. If the connection's declaration matches neither
approved declaration, the daemon serves only its last approved active view,
with the same generation, effective values, layers and sources. It adds the
optional reply field `declaration_pending: { plan_digest?: string }`: `{}` means
no plan yet, while `plan_digest` names a pending plan carrying the connection's
declaration. Unknown members are ignored. Missing keys use the module's schema
defaults. The source remains the daemon's approved store, not a module-owned
copy that could be edited without approval.

The active view may carry a connection-local attempt for `config.applied` to
ACK catch-up. This does not activate a generation or change approved bytes.
`config.status` exposes a module-keyed `declaration_pending` map; settings module
rows and `config.show` expose the same optional marker. After an ACK, status
reports the module running its last approved settings, not failed activation.
Approval of the new declaration resumes normal pending-generation delivery.
Without an approved active view, the existing `config_gated` error remains
(`no_approved_config` availability in SDKs); it never authorizes file reads.
While the approved store is in recovery or has failed its integrity check, the module is refused as before; the fallback never serves a view the daemon cannot vouch for.

**Settings schema annotations.**

`user_file` in `config.declare` is the absolute path of the module's file for the person's settings, in
`<config home>/cortexkit/`. From core 0.25.66 it has one of two names: `<module id>.jsonc`, or
`<module id>.module.jsonc`. The second one is for a computer where a plugin of the same name, which works
without CortexKit, reads `<module id>.jsonc` in a form of its own. A module that supports it declares
`<module id>.module.jsonc` when that file exists at its start, and otherwise `<module id>.jsonc`. Any other path is refused with
`path_invalid`, and an older service refuses the second name, too. Files in workspaces and projects keep one name.

The [config vocabulary](../crates/subc-config/vocabulary.schema.json) defines the
`x-ck-*` annotations admitted by `config.declare`, including `x-ck-layers`,
`x-ck-apply`, `x-ck-kind` and the `x-ck-options` picker metadata.
`config.schema` preserves admitted annotations in the module's normalized schema.

`x-ck-safety` marks user-layer preset values on a bounded scalar or scalar
array setting. See [Declaring a setting for a preset](site/how-it-works/settings.md#declaring-a-setting-for-a-preset).

##### Settings that never ask

`x-ck-guards: false` on a setting says that changing it can't let anything do
more, reach more, spend more or send data somewhere else, for example a color or
the length of a list. With Settings protection on, the trusted Alfonso app then
saves a change of it without "Verify it's you", as long as `settings_changes` is
`prompt_loosening`. `true` means the same as leaving the word out: the change is
confirmed. Only the approved declaration counts, so a new version of a module
can't call its own settings ordinary.

- The word belongs to one setting. It's refused on a group, a map, a variant and
  the elements of a list. In a map, put it on the setting inside.
- `false` is refused next to `x-ck-bound` or `x-ck-safety`, on a credential
  reference, on `x-ck-kind: "path"` and `"json"`, on a text whose `format` is an
  address (`uri`, `hostname`, `ipv4` and so on), and on a list that holds any of
  these. It's also refused on a setting that another one names in
  `x-ck-inherits`, unless that one is `false`, too.
- No rule can recognise a program name or an address in an ordinary text. The
  module's author has to leave the word out there.
- "Spend more" means that a change starts paid work, starts more of it, or
  raises a limit on spending. A number that only makes requests larger or smaller
  that are sent anyway, such as how many memories stand at the start of a chat,
  can be `false`. Give it a `maximum`, so that a typing mistake can't make every
  request huge.
- `Schema::settings_without_classification` in `subc-config` lists the settings
  that have none of `x-ck-guards`, `x-ck-bound` and `x-ck-safety`. A module's own
  test can demand that the list is empty.

A service that doesn't know the word refuses the module's whole declaration. The
first CortexKit release after `ck-subc` 0.25.31 knows it. A module that uses the
word names that release in `requires_core` of its `release-manifest.json`, so
that `ck setup` and `ck upgrade` never install it beside an older service (see
[`setup-and-upgrade-contract.md`](setup-and-upgrade-contract.md)).

##### When a change takes effect

`x-ck-apply` names when a change takes effect: `live`, `new_sessions`,
`route_rebind`, `next_supervision`, `module_restart` or `daemon_restart`.
`new_sessions` means the module takes the change at once but applies it only to
sessions (Fonso sessions, conversations; a Fonso is your long-lived AI partner) that start afterwards; the daemon
delivers it exactly like `live`, restarting and rebinding nothing, and apps can
show it as "Applies to new sessions". A daemon that predates `new_sessions`
refuses it as an unknown value and with it the module's whole declaration, so a
module declares `new_sessions` only after the daemon it runs under accepts it.

On an unstamped install, when a valid user settings edit changes a
`module_restart` field and no changed field requires `daemon_restart`, the
daemon drains and restarts the running module. It does not send `config.changed`
for that edit. The replacement reads the latest settings at start, including
any live fields changed in the same edit, so the module does not need to refuse
the new values at runtime. The daemon does not restart itself after a file edit.

A change of only `live` and `new_sessions` settings restarts nothing and closes
no route. The daemon sends the module `config.changed {generation, fields}`,
where `fields` are JSON pointers. That is only a hint: the module fetches the
whole view with `config.get`, takes it, and answers with `config.applied` if the
view carries an attempt. The Rust client library does all of that and calls
`ModuleHandler::config_apply` with the new view, the same function that gets the
first view after a start.

If one change holds settings of several kinds, the strongest kind decides for
all of them, with Settings protection on or off: a `live` setting that is saved
together with a `module_restart` setting arrives with the one restart.

`x-ck-kind: "schedule"` marks a string setting that says when a background
task runs. It belongs only on a plain `type: "string"` leaf. The value is
either `""`, meaning off, or a five-field cron expression read in the
computer's local time: `minute hour day-of-month month day-of-week`, with
minute 0-59, hour 0-23, day-of-month 1-31, month 1-12 and day-of-week 0-7
(0 and 7 both mean Sunday). Each field is a comma-separated list of `*`, `n`,
`a-b`, `*/s`, `a-b/s` or `n/s` (from n up to the field's maximum, every s).
Only numbers are accepted: there is no seconds field, no `@daily`-style
macro and no month or weekday name. A schedule that can never run, such as
31 February, is refused; when both day fields are restricted, a day matching
either one runs, as in standard cron. The daemon refuses a schedule it can't
run when the change is reviewed, as `value_invalid`, with a message that names
the problem, for example "must be a valid schedule: day-of-week must be
between 0 and 7". A declaration whose default is not a valid schedule is
refused. Apps draw the setting as four choices: Off, Every day at HH:MM,
Every week on a chosen day at HH:MM, and Custom, which shows the raw text.
They write plain cron text back.

`x-ck-kind: "model_ref"` marks a single value as a model id. The following
annotations give apps more display hints:

- `x-ck-table` names a table by an id matching `^[a-z][a-z0-9_]{0,39}$`. Apps
  display maps with the same id in the same module as one table. The rows are
  the union of the maps' keys, and each map supplies one column with its own
  settings path, layers and apply class.
- `x-ck-key-kind` names what a map's keys are. `"model_ref"` tells apps to offer
  the model catalog picker when adding a map key and does not check keys against
  the catalog. `"project_ref"` means the keys are exact project ids: the map lives
  only in the user's own settings file, never in a repository's project or
  workspace file, and apps show only one project's entry on that project's page.
- `x-ck-path: "folder"` or `"file"` tells apps which system picker to offer.
  It requires a string leaf with `x-ck-kind: "path"`. An array of string items
  annotated as folders is shown as one row per folder.
- `x-ck-ordered: true` marks an array whose item order changes behaviour, for
  example a fallback ladder of models or runners. The desktop Settings form
  shows reorder controls only for such lists. Absent means the order carries no
  meaning: apps keep the stored order when saving and show no reorder controls.
- `x-ck-level` sets the minimum technical level for showing a setting:
  `"simple"`, `"advanced"`, or `"expert"`, from least to most technical.
  It belongs on a named property of an object, including a grouping object.
  Tag a tagged union, array, dynamic map, or opaque JSON setting as a whole,
  not its branches, items, values, or nested JSON schemas. Do not tag the schema root.
- `x-ck-kind: "bytes"` marks an integer or number as an amount of data, and apps
  show it in KB, MB or GB. `x-ck-kind: "percent"` marks a number from 0 to 100.
  `x-ck-kind: "duration"` marks a length of time. On a string the value carries
  its own unit, for example `"5s"`.
- `x-ck-unit` gives the unit of an integer or number marked `duration` or
  `bytes`, so apps can show `600000` milliseconds as 10 minutes. With `duration`
  it is `"ms"`, `"s"`, `"min"`, `"h"` or `"d"`. With `bytes` it is `"bytes"`,
  `"KiB"`, `"MiB"` or `"GiB"`, and a bytes value without a unit is in bytes. It
  is admitted only beside one of those two kinds on a single `"integer"` or
  `"number"` type, with a unit from that kind's set, and is refused anywhere else.
- `x-ck-order` is a number that orders sibling settings for display, lowest
  first. Unmarked settings follow the marked ones. The served schema doesn't keep
  the module's declaration order (object keys arrive sorted by name), so
  `x-ck-order` is the only way to order rows.
- `x-ck-section` is a string that groups settings under one heading. The string
  is both the section's title and its identity: settings with equal strings form
  one section, placed at its members' lowest `x-ck-order`, with members in
  `x-ck-order` inside it. Settings without a section stay in the module's general
  group.

`x-ck-table` and `x-ck-key-kind` are allowed only on dynamic maps: objects
with `patternProperties` and no named `properties`. Maps sharing a table id
must use the exact same `patternProperties` key pattern string and the same
`x-ck-key-kind` (or all omit it). A `project_ref` map, including a table column,
also needs an effective `x-ck-layers` of exactly `["user"]`, declared or inherited,
and exactly one key pattern, `^pj-[0-9a-f]{16}$`. `x-ck-ordered` is allowed only on a schema
whose `type` is `"array"`, and only the value `true` is admitted: `false` and
any other value are refused, since absence is the only way to say unordered.
A bad value, placement or conflicting column refuses the declaration as
`schema_invalid` at the offending path. Unlike `x-ck-level`, the table, key kind,
path and order annotations are forbidden even on the opaque JSON setting itself.
These display hints do not affect value validation, layer merging (arrays still
replace wholesale) or approval semantics and never appear in review text. A daemon
that predates an annotation refuses it and with it the module's whole declaration,
so use an annotation only after the running daemon accepts it.

When a setting omits `x-ck-level`, it inherits the nearest object group's declared
level. An explicit level on a descendant must be the same or more technical;
a simpler one is refused as `schema_invalid`. Apps treat a leaf with no declared
or inherited level as `advanced`, and treat any unrecognized level as `expert`.
An explicitly tagged group hides its whole subtree below its declared level.
An untagged group is visible when any setting inside it is visible. The same
visibility rule applies to sections named by `x-ck-section`: those strings have
no level of their own. `config.schema` carries explicit `x-ck-level` annotations
through unchanged, and the canonical schema digest includes them. It does not
fill in inherited or default levels.

Settings can also tell apps when a choice or setting is useful:

- `x-ck-requires` lists one or more versioned strings from a module manifest's
  `capabilities.provides`, for example `["exec-remote/v1"]`, not the role objects
  in the top-level `provides`. It can mark a group, a whole setting, or one value
  in a titled `oneOf` choice. A capability counts as present when an enabled,
  configured module declares it in its latest accepted registration manifest,
  even if the module is stopped or busy.
- `x-ck-shown-when`, for example `{"setting":"/enabled","equals":true}`, tells
  apps to show a setting only when another setting in the same module has the
  given value. Apps compare against that setting's effective value, as
  `config.show` reports it in `effective`, so a default counts. The JSON pointer must name a different, existing leaf that is
  not hidden by `x-ck-hidden`. The comparison value must be a string, number,
  or boolean. Use this hint only on a setting the module ignores while the
  condition is off.
- `x-ck-platforms` lists one or more of `"macos"`, `"linux"`, and `"windows"`,
  without repeats. It marks where a setting or group is useful.
- `x-ck-hidden: true` tells apps never to show the setting or anything in the
  group. The module still accepts the setting in its file, and `config.show`
  still reports its value. Use `true` or leave the hint out.
- `x-ck-needs-fleet: true` tells apps the setting or group only works after this
  computer joins a fleet. Apps check the computer's fleet state and show the
  setting or group as unavailable with a way to join. The daemon does not report
  this hint in `dependencies`. Use `true` or leave the hint out.

Like `x-ck-level`, these hints go on named settings or groups, not the schema
root or the contents of an array, dynamic map, tagged union, or opaque JSON
setting. Only `x-ck-requires` can also mark an individual titled choice value.
The hints are included in the schema digest. They do not change which values
are valid or erase stored values. `config.schema` and `config.show` include a
`dependencies` list only when a marked location has an unmet requirement or is
not for the current system. Each row gives the setting or group's JSON pointer
in `path`, and gives `value` only for an individual choice. It lists missing
capabilities in `unmet_requires` and reports a platform mismatch with
`not_on_this_system: true`. When core's list of CortexKit modules has providers
for any of the row's unmet capabilities, `provided_by` lists those modules once
each as `{module_id, name}` in list order. A listed module may already be
installed but turned off, so apps can compare with the module catalog to choose
between “Install” and “Turn on”. Apps evaluate `x-ck-shown-when` and
`x-ck-needs-fleet` themselves.

`x-ck-inherits` describes a fallback within a module. For example, a provider
override can declare `"x-ck-inherits": "/accounts/strategy"`. If the override
is absent from every layer, the editor can show “Uses the account setting”
with the target value from `config.show`'s `effective` object. The module
implements the fallback; the daemon does not copy values or change `sources`.
The hint can mark a property inside a `patternProperties` map, but the JSON
pointer must name a fixed property in the same module. The source cannot have
a `default` or point to itself or another property with `x-ck-inherits`.
`type`, `enum`, and `x-ck-ordering` must match exactly, including presence and
array order. Deploy a daemon that accepts the hint before any module declares
it; older daemons refuse unknown `x-ck-*` annotations.

A managed value can list scalar types (`string`, `number`, `integer`, `boolean`).
An overlay replaces it and may use a different listed type. For arbitrary JSON
shapes, declare `x-ck-kind: json`: the user layer sets the whole field, optionally
constrained by supported JSON Schema assertions, and review shows whole old and
new values. The field's own settings key is managed; keys inside it are not.
Workspace and project layers cannot set the field. A default, if declared, must
validate. A top-level `null` value for the field is refused, but nested nulls are
allowed. The [config crate guide](../crates/subc-config/README.md#schemas-and-layers)
lists supported assertions, bounds, and annotations forbidden inside opaque JSON.

An optional `x-ck-setup` on a top-level, named object property marks a settings
section as a feature the setup wizard can offer:

```json
"x-ck-setup": {
  "feature": "journal_reads",
  "order": 10,
  "recommended": {"/journal/read": true}
}
```

All three members are required, and no others are allowed. `feature` is a stable
module-local id matching `^[a-z][a-z0-9_]{0,63}$`, unique across the module's
sections. `order` is an integer; lower values sort first, with ties sorted by
`feature`. The annotation carries no wording: the wizard uses the section's own
`title` and `description`. There is at most one annotation per section. Root,
nested, array-item, pattern-property and union-branch annotations are refused;
keeping sections at one level prevents overlapping features.

`recommended` is an object, possibly empty. Its keys are JSON Pointers from the
module settings **root**, not from the section. Every pointer must resolve through
named `properties` to a field inside that section; nested named descendants are
allowed, but structural object targets, array-item targets, pattern-property
targets and unresolved discriminated `oneOf` targets are refused. Values must pass the field's schema
validation, without checking membership in dynamic `x-ck-options` catalogs,
just as declaration defaults do.
A target whose schema contains `x-ck-kind: credential_ref` anywhere is forbidden,
including an empty array with credential-bearing items: credentials are chosen
with the picker, never proposed by setup. Malformed annotations, duplicate feature
ids, invalid or unresolved pointers and invalid values refuse the declaration with
`schema_invalid` at the section's settings path.

Recommendations are only wizard proposals. They are not defaults and do not
change any value applied by the daemon. See the
[setup schema sample](../vectors/config-settings-v1/schema-setup.reply.json),
generated by the daemon's `config.schema` handler.

`config.watch` opens with a `resync` containing module rows and `stamped`, then
sends `change` events when a row's settings metadata changes. A later `resync`
replaces the whole state when the module set or stamp changes. Reopening always
starts with another complete resync. Each connection can have at most four open
`config.watch` subscriptions. A fifth is refused with `too_many_watches`. The
first `resync` can take some seconds, for example while a settings file has an
error. The connection's other requests don't wait for it, and don't wait for a
plan either. The plans of one connection are made one at a time.

Set `projects: true` to include rows for registered projects with a stored tuple,
a proposal, or a present settings layer. Rows are sorted by `(module_id, project_id)`,
with the user row first for each module. Project rows and their `change` events
carry `project_id` and, if known, `workspace_id`. When a row disappears (for
example, the registry drops a project), a `resync` replaces the old rows.
Without `projects: true`, both the rows and events stay user-only, as does
`config.modules`.

The module row (the one without `project_id`) and its `change` events may
include `view_problems`, `more_view_problems` and `project_scan_incomplete`,
with the same shape and 16-entry limit as the
[declaration receipt](module-surface.md#2-start-up). This diagnostic covers
the user and project views even when project rows were not requested. An
incomplete project scan can fill in on a later read or watch event. On a
stamped store this checks approved layers against the current declaration;
it does not report whether an unapproved proposal would pass. A watch change
without these members clears the previous declaration diagnostics for that row.

Module rows, watch changes and successful `config.show` replies may carry
`file_error: {code, message}`. It describes a file observation failure, for
example `value_invalid` or `input_unavailable`, and does not change the row's
`status`. When the daemon identifies a file, `path` is its
absolute settings path. Project and workspace files also include `layer`
(`"project"` or `"workspace"`). Without `layer`, `path` names the module's own
user settings file; without either field, the error concerns the combined
settings. `pointer` is the JSON pointer of the setting at fault, omitted for
errors that do not single out a setting, such as a whole-file parse error.
For a file with repeated keys, `code` stays `value_invalid` and `message`
names the repeated JSON Pointers in file order (at most five, then how many
more there are), the line of each second occurrence and what to keep, never a
setting value. Apps should use `code` and `pointer` to interpret a diagnostic and display
`message` as human-readable text, never parse it. A shared workspace file can
produce a row for each project that reads it, with the same layer and path.
A file that fails validation for one module and project marks only that
module and project's row.
Approved effective values, sources and layer documents are
not replaced by the broken file. One-shot `config.modules` and `config.show`
reads report this diagnostic without a settling grace.

A watch confirms the same failure on two observations separated by its
two-second polling interval before exposing `file_error`. Repeated publication
wakes do not shorten that grace. A single incomplete save keeps the last good
row silently. A newly opened watch with a failing file waits for the same short
grace before its initial resync. Persistent bad files do not close the watch:
once the file parses again, the next event omits `file_error` and carries the
current row. Other refusal classes retain their existing behavior.

**Notes after an update.** With Settings protection on, a successful
`config.show` may carry `notes`: what the module's last update means for its
settings. Each note has the `path` of the setting (empty for all of them), a
`code`, a finished sentence in `message`, and optionally `version`, `suggested`,
`previous`, `source` and `project_id`. A reader that doesn't know a code shows
the sentence.

| `code` | Meaning |
| --- | --- |
| `new` | The setting is new, and the built-in value applies. |
| `kept` | The value comes from an earlier version: `source` is `earlier_version`, and `suggested` is the built-in value of `version`. `sources` says `default` for the path, because older readers accept no other word there. Setting the suggested value is an ordinary change of the setting and removes the note. |
| `replaced` | `version` doesn't accept the value from before, which is in `previous`. Without `previous`, the setting had no value and now needs one. |
| `removed` | The setting is gone, and a settings file still has a line for it. |
| `waiting` | The user's settings file sets something new that isn't used before it's approved. With an empty `path`, all settings of the new version wait. |

A reply with `through` has no notes, because it shows a preview and not the
values in force. `config.status` has the notes `kept`, `replaced` and `waiting`
of the user settings of all modules in `setting_notes`, by module, and the ones
about projects' files described next. The
generation that an update records has them in
`changeset.apply_plan.setting_notes`.

A note `new` stays until the module's next update that changes its settings.
Reading it, changing the setting, approving and restarting don't end it, and
neither does an update with the same settings. The note names its version, so it
stays true. A page can rely on that: it shows the note as often as it's opened,
and needs no memory of its own. Turning Settings protection off ends these
update notes, but not the notes about unused settings below.

**A project's file that doesn't fit completely.** Everybody who works in a
repository shares its `.cortexkit/<module>.jsonc`, and their computers have
different versions of the module. So the service leaves out the smallest piece
of that file that doesn't fit, and the rest counts:

- A setting that this version doesn't know, one with a value it doesn't accept,
  or one that a project's file can't set is left out alone. A list is one value.
- An object goes as a whole when it lacks a member that it needs.
- An object that exists only because of this file, such as a new entry of a
  map, goes as a whole when a limit in it (`x-ck-bound`) doesn't fit. If the
  object is also in a lower layer, that layer's limit counts, and only the
  member goes.
- A setting marked `x-ck-fleet` goes as a whole when a part of it doesn't fit
  and there is a value for all computers, so that value stays.

What remains is then checked like any other file. If it still doesn't fit, for
example because it loosens a bound or a required setting of the root is missing,
the whole file is refused. So is a file that isn't JSONC or has no object at its
root. The user's and a workspace's module settings files leave out only settings
this version doesn't know. A wrong type or value, a bound violation, or a missing
required setting still refuses the file. `daemon.jsonc` and `subc.jsonc` keep their
own rules. Edits through the service still refuse unknown settings and other
values that don't fit.
In user and workspace files, an unknown member of a list item is left out by
itself; in project files the list is one value.

The result is always the one that the same file would have without the lines
left out. A project's file can't rely on a limit that an older version doesn't
know: that version leaves the limit out and uses the rest.

`config.show` names the pieces left out of the selected view in `notes`, and
`config.status` names them in `setting_notes`, also with settings approval off.
These notes carry a `layer` of `user`, `workspace` or `project`. User notes have
no scope ID, workspace notes have `workspace_id`, and only project notes have
`project_id`. The notes identify the path, not the value.

| `code` | Meaning |
| --- | --- |
| `unknown` | This version of the module doesn't know the setting, or a part of it. |
| `invalid` | The value has another type or shape, or isn't allowed. |
| `not_allowed` | The setting exists, but a project's file can't set it. |
| `waiting` | The file was approved before this version knew the setting, so nobody has decided about the line. It counts once it is changed and the change is approved. |
| `more` | Only with an empty `path`: how many more pieces aren't used. `config.show` names up to 512, and `config.status` up to 64 for each layer and module. |

`warning: true` says that a known limit doesn't count on this computer. An
unknown setting can't be identified as a limit. With protection on, approval
keeps the original bytes. A setting previously approved when the module knew it
counts again when that version returns. A line approved while unknown stays
out when a version first recognizes it; the note then says `waiting`.
`config.show` keeps the project's file as it is in `layers`, but leaves unused
settings out of the user and workspace documents there. The service keeps the
original file bytes and digests, including when a service edit changes another
setting. What modules get is described in
[the module surface](module-surface.md#a-projects-file-that-doesnt-fit-completely).

An unstamped `config.show` has no approved view to fall back to: if its live file
cannot be parsed, the call keeps the file's own refusal code and message, the
same pair a watch reports in `file_error`. Watch rows contain metadata, not
effective settings values. An unstamped page keeps a previously loaded good
view when available; a module that has never parsed has no values to display.
The daemon does not fill that missing view with defaults.

The Rust client exposes `ConfigFileError` and the optional fields on typed
settings replies and events. Older readers may ignore the additive members.
See the [settings wire samples](../vectors/config-settings-v1/README.md) for
ordinary reads, file diagnostics and edit-plan requests.

**Project views and cutoffs.** `config.show {module_id, project_id, through?}`
returns the selected project's merged values and their sources. Precedence is
defaults, user, workspace, then project. Workspace and project files live at
`<registry root>/.cortexkit/<module_id>.jsonc`; module declarations cannot supply
repository roots. Workspace files apply only under a workspace root that
Entorhinal reports as approved. If approval is missing or not recognized, the
workspace file is ignored. Project roots must independently meet their own
eligibility rules. If an eligible project root is also an approved workspace
root, that file counts once, as the project's layer for that project. Other
workspace members can still read it as their workspace layer. `layers` lists
present files: user layers carry no IDs, workspace layers carry `workspace_id`,
and project layers carry `project_id`.

An optional `through` (`default`, `fleet`, `user`, or `workspace`) selects an
inclusive cutoff. `default` shows only schema defaults; `fleet` shows defaults
plus the applied fleet layer, without user, workspace, or project values.
After a person approves a configuration stamp, these views come from the
project's own approval, not the module's current user generation. A dropped
project still shows its stored tuple, even during a registry outage. Without a
stored tuple, a known layerless project shows the user view. Without
`project_id`, show keeps its user-only behavior, including for `through: "workspace"`.

### Configuration plans and approval

The opt-in `config.gate` capability advertises standalone configuration bodies,
not new variants of the legacy exhaustive client control enums:

| Op | Result |
| --- | --- |
| `config.status` | Stamp state, integrity mode, proposals, missing approval surfaces, platform warnings, approved-but-inactive differences, optional settings file diagnostics and optional `root_io` health. [`approval`](#since-when-settings-protection-is-on-or-off) says since when Settings protection is on or off. |
| `config.program_check` | Whether modules could start with new program files, asked before anything stops for them. See [below](#checking-new-program-files). |
| `config.safety_levels` | Compute which safety preset matches the current user settings. |
| `config.safety_question` | Read the safety question's answer state and card copy; listed in `subc_ops`. |
| `config.safety_asked` | Record that the safety question has been answered on this computer; listed in `subc_ops`. |
| `config.stamp`, `config.plan`, `config.unstamp`, `config.rollback` | A reviewable plan and digest; none commits configuration. `config.stamp` turns Settings protection on and `config.unstamp` turns it off. The service then takes over [the settings files of projects](#the-settings-files-of-projects-when-protection-goes-on). See [Turning it on without a question](#turning-settings-protection-on-without-a-question), [Turning it off](#turning-settings-protection-off) and [Adding and removing modules](#adding-repairing-and-removing-modules). |
| `config.plan_program` | A plan that approves the program files of one module as they are now, and nothing else. Listed in `subc_ops`. See [below](#approving-one-modules-changed-program). |
| `config.plan_level` | Return the reviewable edit plans for a safety preset. |
| `config.plan_level_all` | Return the plans to save a safety preset, including matching defaults. |
| `config.apply` | Applies the plan after any required approval, then reports `generation` and `restart_required` (always serialized; absent on older replies means false). For a module's process the change can [wait for a card](#changes-from-a-modules-process) instead. |
| `config.history` | Retained generations and summaries of pruned history. |
| `config.revert` | Restores the files a pending file-capture plan covers to their approved bytes, skipping any file edited since review. It is listed in `subc_ops`, so a client can tell whether the daemon serves it. |

#### Checking new program files

With Settings protection on, the service refuses some program files at the start.
`config.program_check` asks about files that aren't installed yet:

```json
{"op": "config.program_check", "modules": [
  {"module_id": "aft", "programs": [
    {"path": "/home/example/bin/ck-aft", "file": "/tmp/download/ck-aft"}]}]}
```

`path` is where the module's program is installed, and `file` where its
replacement lies now. The reply has one row for each module, in the same order:

```json
{"op": "config.program_check", "stamped": true, "modules": [
  {"module_id": "aft", "admitted": false, "stopped": {
    "code": "needs_approval", "message": "Settings protection is on, and …"}}]}
```

- `stopped` is what `supervisor.list` would say about the module after a refused
  start. It is absent when the module is admitted.
- `stamped` is false when Settings protection is off. Then everything is admitted
  and no file is read. A request with an empty `modules` only asks for this.
- Programs of the module that the request doesn't name are checked as they are
  installed. A `path` that isn't one of its programs is ignored.
- On macOS the program can lie inside a small app of the module. `path` still names
  the program in `bin/`, which is then a link into the app, and `file` names the new
  program itself, not the app's folder. When `file` is
  `<Name>.app/Contents/MacOS/<program>`, the service checks it as the program of the
  module's app, and otherwise as a plain file in `bin/`. So an update that brings an
  app and an undo that takes it away get the answer that the start gives.
- On macOS, a `file` on another disk or in a folder that macOS guards, such as
  Downloads, is not read and not admitted: macOS would ask the person first.
  On Windows, the same holds for a `file` on a network share: Windows would sign
  in at that server as the person.
- The service uses the release lists that are kept on this computer, also one
  that isn't the current list yet.

The operation changes nothing, and it needs the same connection as
`config.status`. It is no promise: the start checks the files again. An older
service answers `unknown_control_op`.

Samples are in
[`vectors/config-program-check-v1/`](../vectors/config-program-check-v1/README.md).

When a supervised module is in an accepting drain, `supervisor.list` includes
`drain: {started_ms_ago, ends_in_ms, waiting?, more?}` on its row. No report
means `waiting` is absent, not `[]`. Ages in a report advance between reads.
The whole `drain` field disappears when acceptance ends; older services omit
it. Check `server.describe.subc_ops` before offering `supervisor.drain_now`.

`supervisor.restart`, `supervisor.reload` and `supervisor.swap` make the same
check for the installed file before anything stops. If the start would be
refused, they answer `config_gated` with the reason, and the module keeps
running.

#### Which programs a plan approves

Turning Settings protection on also approves the programs that are on the computer
at that moment, and `config.plan_program` approves a changed one. For both, the
plan's view has rows that say what these files are:

```json
{"module_id": "basal", "name": "Automations", "path": "/home/example/bin/ck-basal",
 "bytes": 39744976, "sha256": "8de0…", "version": "0.1.12", "origin": "release",
 "signer": {"state": "signed", "name": "Developer ID Application: …", "team": "5R5846NBPW"}}
```

- `path` is where the file is, with links followed. A program inside the module's own
  app on macOS has the path in `bin/` that links to it: people know that one.
- `origin` is `release` when a signed release list that this computer keeps names
  exactly this file. It is `development` when a development record on this
  computer names it; only our own test builds of the service know such records.
  Everything else is `other`, also when the service can't tell. A reader treats a
  word that it doesn't know as `other`.
- `version` comes from the signed list, so only a release has one, and it's `null`
  otherwise. The service never starts a program to ask for its version.
- `signer.state` is `signed`, `unsigned`, `invalid` (the signature doesn't fit the
  file) or `not_checked`. Only a signed file has a `name`, and a `team` if its
  certificate has one. A signature that names nobody, as the tools on a Mac give
  every program they build, counts as `unsigned`. On Linux and Windows the state
  is always `not_checked`, and on a Mac it can be, for example when macOS answers
  too late, or for a file that is no longer there. A page then says nothing about
  a signer, and it treats a word that it doesn't know the same way.

The rows are for display. They stand in the view beside `plan`, never in
`plan.changeset.apply_plan`, and the digest doesn't cover them. It covers the path,
size and checksum of each program, as before.

For a hand edit reviewed by `config.plan`, `plan.changeset.launch_manifests`
names a module's changed launch entry in `entry` and each changed program file
in a `program:<path>` member. Each has `old` and `new`; `old: null` means new,
and `new: null` means removed. Inside a present side's `value`, a program has
`path`, `raw` (the SHA-256 of its bytes), `length` and `file` (the file
identity). The service captures `raw` when it makes the plan. At `config.apply`
it checks the file again and refuses if the reviewed input has changed; one
such refusal has the code `config_changed_since_review`.

The launch manifest's `origin` is `other` for these hand-edit rows; it does
not establish where the program came from. Other records can say `release` for
a release declaration or `development` for a development declaration. These
are distinct from the display rows' origins above. A reader that encounters a
member it doesn't understand in `launch_manifests` or `policy_changes` must
not offer Approve.

Samples of hand edits are in
[`vectors/config-plan-programs-v1/`](../vectors/config-plan-programs-v1/README.md).

`programs` in the view of `config.stamp` has one row for every program file of
every configured module. A page counts the releases and names the others. An
absent `programs` means that there are none, or that the service is older.

#### Approving one module's changed program

For a module of your own, run `ck config approve-program <module>`. It shows
each changed program file and asks whether it's you at this computer, then
waits up to 20 seconds to see whether the module runs. For a CortexKit module,
run `ck upgrade` to put CortexKit's version back.

```json
{"op": "config.plan_program", "module_id": "aft"}
```

The answer is a plan `view` like that of `config.plan`. For a module of your own,
`config.apply` can ask at this computer when the module ID and full program path
fit in one Verify it's you question. It does not send that question to other
devices. The view lists every changed program file of the module:

```json
"program_changes": [{"path": "/home/example/bin/ck-aft", "old": {…}, "new": {…}}]
```

`path` is the path the module starts the file by, and `old` and `new` are rows as
above. `old` is `null` for a file that is new, and `new` for one that is gone.
Unchanged files aren't listed.

- The plan approves the bytes that are there when it is made. If one of the
  module's program files changes before the approval, `config.apply` refuses with
  `plan_stale`.
- The start command, the arguments and all settings stay the approved ones.
  Changed settings files, also of the same module, and changed programs of other
  modules keep waiting.
- `pending_plan` never names such a plan, and `config.revert` refuses it with
  `revert_not_capture`.

| Refusal | Meaning |
| --- | --- |
| `unknown_module` | No module with this id is approved here. A module that was added to `subc.jsonc` and not approved yet is unknown, too: its start command is a setting, and `config.plan` approves it. |
| `not_stamped` | Settings protection is off, so there is nothing to approve. |
| `nothing_to_approve` | The files are the approved ones, or a release that starts without a question. |

If a file can't be read, the code is that of the failed read, for example
`program_missing` or `program_refused`. The same clients may call this
operation as `config.plan`, but a connection of a module gets `unsupported_control_frame`. An older service
answers `unknown_control_op`, and its `subc_ops` doesn't list the operation.

Samples are `plan-program.*.json` in
[`vectors/config-settings-v1/`](../vectors/config-settings-v1/README.md) and
`stamp-plan.programs.json` in
[`vectors/config-stamp-v1/`](../vectors/config-stamp-v1/README.md).

#### Turning Settings protection on without a question

On a computer that holds exactly what `ck setup` installs, there is nothing for a
person to look at. The view of `config.stamp` then says so, and `config.apply` of
that plan needs no check, from any local program of the same user:

```json
"standard": true, "safety_level": "balanced"
```

- `standard` is only in a plan that turns protection on. An absent member means
  that the service is older, and the plan needs the review.
- `safety_level` is the level that the settings match. It's absent when they match
  none. It's for display.
- `config.history` and `approval` name the channel `standard_installation`, and
  history has `presence_skipped: "standard_installation"`. Older readers show the
  channel as `unrecognized`.

Otherwise the view has `"standard": false` and says what differs. Such a plan
needs the review in Alfonso:

```json
"not_standard": [{"code": "arguments", "message": "Automations starts with other options than Setup writes.",
  "module_id": "basal", "name": "Automations", "file": "/home/example/.config/subc/subc.jsonc",
  "setting": "/modules/basal/args"}]
```

`message` is a finished sentence. `module_id`, `name`, `file`, `setting` (a JSON
pointer in that file) and `program` are present when they apply. A reader shows
the sentence of a code that it doesn't know.

| Code | What differs |
| --- | --- |
| `turned_off_before` | A person turned Settings protection off on this computer before. Only a person turns it on again, for good: a restart or an update doesn't change that. If it's the only difference, "Verify it's you" is enough. |
| `already_on` | Settings protection is on already. A change needs its own approval. |
| `approval_unknown` | The service can't read what was approved before. |
| `unknown_module` | The module isn't one that `ck setup` installs, or the service doesn't know where CortexKit is installed. |
| `other_program` | The module starts another file than CortexKit's own. |
| `not_a_release` | A program file, also one that a module starts itself, isn't a current release for this kind of computer in the signed lists here. A test build of the service also takes a build with a matching development record. |
| `arguments`, `environment`, `launch_setting` | Another part of the module's entry isn't the one that Setup writes. |
| `declaration_missing` | A line that keeps other programs out is missing: `reserved`, `registration_channel`, or an entry of `reserved_capabilities`. `ck upgrade` adds it. |
| `vault_key_path` | The vault's key lies in a file that somebody chose. |
| `service_setting` | A member of `subc.jsonc` outside `modules` isn't the one that Setup writes. |
| `setting_changed` | A setting has a value that is neither the built-in one, nor one that Setup writes, nor one of a safety level. |
| `looser_than_balanced` | A setting has a value that only the safety level Open has, also when it's the built-in one. Without this, a program could set the value that asks nobody and then turn protection on. A computer that was set up at Open therefore needs the review. |
| `settings_file_refused` | A setting in the module's settings file isn't accepted, or the file can't be read. `message` names the file, and the setting if one is at fault. |
| `settings_not_declared` | There is a settings file of a module that hasn't run yet, and it isn't the one that Setup writes. The file doesn't count if the module's process is proven to run its genuine program, is ready (its registration doesn't say `ready: false`, and it has answered a health check) and has declared no settings: then it has no effect in CortexKit. When the module declares settings later, the file waits for an approval. |
| `process_not_checked` | The service hasn't confirmed that the running process, which said what settings the module has, runs the module's program file. After a start this takes a moment, so ask again after a few seconds. If it stays, restart the module. |
| `project_settings`, `projects_unknown` | A project or workspace has settings of its own, or the service can't tell. |

A `proxy` in `daemon.jsonc` is always such a difference (`setting_changed`), also
when Setup wrote it, because the service can't tell who wrote it.

If a plan has no other difference than the proxy and `turned_off_before`, "Verify
it's you" at this computer approves it instead of the review: "Turn on Settings
protection", and with a proxy also ", and use the proxy http://proxy.example:8080
(not for intranet.example)". `ck config protect on` asks it. An older service asks
only when the proxy is the one difference.

The members are for display and outside the digest. What decides is the service's
own judgement: when the plan is applied, it looks at everything again and judges
exactly the bytes that it then approves. If anything has changed since the plan,
the answer is `plan_stale`.

The table of standard entries is in `crates/subc-daemon/src/config_gate/standard.rs`.
`ck setup` writes its entries from the same table.

Samples are `stamp-plan.standard.json` and `stamp-plan.not-standard.json` in
[`vectors/config-stamp-v1/`](../vectors/config-stamp-v1/README.md).

#### The settings files of projects when protection goes on

Without Settings protection, the settings files of projects and workspaces count as
they stand (`.cortexkit/<module>.jsonc` in their folders). The plan of `config.stamp`
holds none of them. So that their values don't stop counting, the service takes the
files over by itself right after the approval (from daemon 0.75.3):

- Just before it turns protection on, it notes the SHA-256 of each such file. Then it
  asks the modules about the files and approves exactly those contents. Nobody is asked
  again, because the yes was given while the files counted.
- That is a second generation in `config.history`, usually within seconds. Its
  approval channel is the one of the `config.stamp` generation before it. Its plan
  changes nothing but files of projects and workspaces.
- `config.apply` of the stamp answers without waiting for it. Until it's done,
  `config.status` can still name the files in `waiting_project_files`, and a project
  uses the settings of the whole computer.

A file stays out and [waits for its own approval](#a-projects-file-that-waits) if:

- it doesn't hold what it held when protection went on, or wasn't there then;
- its module refuses it, or it can't be read or used;
- its module doesn't run. The service tries again every five seconds and when a
  module registers, for at most five minutes.

A file that stays out doesn't hold up the others. A change of the person's own
files, of `subc.jsonc` or of a program is never part of this and waits as always.
Reading the folders delays the switch by a few seconds at most: a folder that
doesn't answer in a second is left out. If the list of projects doesn't come in
time, protection goes on without this step.

There is no operation for it. It runs only after an approval that turned protection
on, not when it was on already, and a service that starts again doesn't go on with
it. When protection goes off, it ends. One line in the log says at the end how many
files of how many projects were taken, and names module, project and reason of each
one that stayed out.

#### What happens to running modules

When Settings protection goes on, a module's process keeps running if a start
under the new approval would give exactly the same process. Its routes stay open,
and requests on them are answered. From then on it's treated like a process that
was started under the approval. Every other process is stopped and started again.
The rule is the same for a standard installation and for a review in Alfonso.

The service decides this from what it knows itself, never from what the process
says. All of this must hold:

- The service started the process, or got it from the service before it in an
  in-place upgrade together with these facts.
- The process was proven at its start to run a release, and that is the approved
  program, with nothing but its one file. That very file is still in its place. A
  copy with the same bytes doesn't count. If protection was on before, the check
  from that time counts instead, also for a program that isn't a release.
- Program path, arguments, environment, working folder, protocol and container are
  those that a start would use now. The environment includes what the module
  inherits from the service, and the `proxy` from `daemon.jsonc`. So if Setup writes
  a proxy and turns protection on in one step, every module starts again.
- The module registered over its private channel, and nothing used its launch
  nonce to act in its name. A start under an approval gets no nonce.
- Nothing differs in the settings that the module reads only at its start,
  compared with those that this process was given first. A module that takes
  another changed setting while it runs gets `config.changed`, as usual.

`config.apply` answers when the last module is done. If all of them keep running,
that is at once.

A process that an older service handed over in an in-place upgrade is started
again, because an older service doesn't say how it was started. The logs of the
service name the reason for every module that is replaced.

#### Turning Settings protection off

"Verify it's you" at this computer approves the plan of `config.unstamp`. The
question is "Turn off Settings protection, so that any program you run can change
CortexKit's settings", and it names the program that asks. The
trusted Alfonso app can approve it as before. A phone and another computer can't.

#### Adding, repairing and removing modules

While Settings protection is on, a changed `subc.jsonc` waits for a review in
Alfonso. The view of `config.plan` has `module_set` when the change is a simpler
one:

```json
"module_set": {"added": ["insula"]}
```

- `added` and `repaired` name modules whose entry is now the standard one. All
  their programs are current releases, and nothing else changes.
- `removed` names modules that are gone from the file, together with their
  settings. A plan either removes modules or adds and repairs them.
- A changed `proxy` in `daemon.jsonc` may come with either, because Setup writes it
  in the same run. If anything else in that file changes, the plan has no
  `module_set`.

"Verify it's you" at this computer then approves the plan, with one question for
all modules: "Add Usage Limits and Voice and Media to CortexKit" It names as many
as fit, and then says "and 3 more". Without a way to ask here, only the review in
Alfonso is left. A proxy that changes, too, stands whole at the end of the question:
", and use the proxy http://proxy.example:8080 (not for intranet.example)" or
", and stop using the proxy http://proxy.example:8080". Modules can be counted
instead of named, the proxy can't be shortened. If it doesn't fit into 140
characters, the review in Alfonso is left. The parts that are always installed can't be removed this way;
`config.apply` answers `always_installed` with a sentence.

A module says which settings it has when it runs, so after its entry was approved.
When a module without approved settings declares them for the first time, and its
process was launched from a release in the signed lists, the service approves the
declaration by itself, with the channel `release`. The module starts with its
built-in values and with those that Setup writes for it. Any other line that its
settings file already holds, for example from an earlier installation, isn't in
force and waits like every change of the file. A program that isn't a release, and
another declaration later, wait for an approval.

`ck upgrade` also changes entries of modules that are approved already. The
service takes these changes over by itself, as a new approved generation of the
channel `release`:

- an entry that was standard for an earlier version and is today's standard one,
- the entry of a part that belongs to an approved module, such as the hub of the
  message bus, if it's the standard one and its program is a release,
- a new line `"reserved": true` or `"registration_channel": true` in an entry that
  a person changed otherwise. The rest of that entry stays as it was approved.

Everything else in the file keeps waiting. `ck` sees such a generation in
`config.history`, named "CortexKit release: " with the modules.

The sample is `plan.module-set.json` in
[`vectors/config-stamp-v1/`](../vectors/config-stamp-v1/README.md).

#### Since when Settings protection is on or off

```json
"approval": {"on": true, "since_ms": 1798099343400, "channel": "attested_desktop"}
```

`config.status` has this member while the service can read its approved settings.
`since_ms` is when approval was last turned on or off, in milliseconds since 1970,
and `channel` says how a person confirmed it, with the words of
`approval_channels`. The service writes both together with the change itself.
Approving everything again while approval is on changes neither.

Both are `null` when the service doesn't know: approval was turned on or off by a
version without this member, such a version has rewritten the store since, or
approval was never on. A page then says that approval is on or off, and nothing
about since when. It doesn't use the time at which it learned that, or the time of
an entry in `config.history`.

A page can tell the person that somebody turned approval off elsewhere: it
remembers `since_ms` for each computer, and a newer one with `on: false` and
another channel than its own is news. The first reading, and one without
`since_ms`, isn't.

Every returned plan view includes `unstamped`, a boolean that is true exactly
when the store was unstamped at plan creation. `config.plan_get` returns the
same value stored with the pending view. An absent `unstamped` member in an
older reply means "not stated", not `false`. Like the optional display-only
`settings_file_change` grouping, `unstamped` is outside the canonical plan and
does not enter its approval digest.

An edit path may name a declared map entry or a field within it, but not an
array item; discriminated unions can be set or removed as whole values.

`ck config plan` followed by `ck config apply <digest>` replaces edit-and-rescan
on a stamped daemon. The terminal is not a trusted surface and a client's claim
to have reviewed a diff grants no authority. A stamp is approved in the desktop app only, or needs no check on a
standard installation.
When approval is required for another plan, it needs a trusted desktop or phone
review unless the entire change fits the Verify it's you prompt. The short question
normally covers one setting in one file. The daemon-generated description must remain
unaltered, with no sanitizer substitutions or target truncation, in the 200-character
summary (target names are limited to 64 characters). Such a small change may
use Verify it's you without a review. On Linux, the question can also hold up to ten changes of one module's
settings file or of `subc.jsonc`, one on each line with the setting's path, the old
and the new value, if the whole text stays under 1,500 characters. Each line follows
the rules for a single change. A plan that changes only one settings file of one
project can also use this question. It names the file by its full path; if the path
doesn't fit or can't be shown exactly, the plan needs a review. A change to your
own file can be asked about even when projects inherit the same change; the
question shows the setting once. If the prompt can't
show the old and new values distinctly (for example, two spaces would look like one),
the change needs the fuller review. In `subc.jsonc` only `port`, `drain_timeout_ms`,
`route_bind_relay_timeout_ms`, `activity` and `log` count, and in a module's entry
`enabled`, `health`, `log`, `restart` and its timeouts; every other change there needs
the review. The list is never shortened: if one change can't be shown, nothing is
asked, and the message of the refusal says what helps. On macOS and Windows, one
question holds one change. Rollback, declaration changes and program changes are
never small. An unstamp and a plan with `module_set` have questions of their own. So
has a plan that changes only `proxy` in `daemon.jsonc`, address and exceptions
together: "Use the proxy http://proxy.example:8080 for CortexKit's connections (not
for intranet.example)" or "Stop using the proxy http://proxy.example:8080 for
CortexKit's connections", if it fits into 140 characters. No legacy
`privileged_operator_prompt: "log"` policy or operator-app shortcut approves a
plan. Unavailable review returns `approval_surface_unavailable`. If the phone
approval service answers the consent request with an error whose code is
`approval_surface_unavailable`, `config.apply` returns that code too: no
generation is created and the plan stays pending. Other phone error codes,
declined approval and unanswered cards return `approval_declined`. Its
`detail.reason` is `timeout` when the local question ends without an answer,
`not_authenticated` after a wrong password on Linux, and `backoff` with
`detail.retry_after_ms` if nobody was asked because of too many
declines. Changed plan
inputs return `plan_stale`, without supplying a new digest.

The default `settings_changes: "prompt_loosening"` lets an attested desktop
channel skip Verify it's you for a change that only tightens rules. Each
changed existing leaf must have an `x-ck-bound` schema hint and move in its
direction from both the last approved effective value and the active effective
value if they differ: `raise_only` allows a value at least as high, `lower_only`
a value at most as high, and `subset_only` a subset. Adding a key counts as
tightening only on an object marked `x-ck-absent: "loosest"` and only if the key
is also new in the effective settings. Removing a key, changing an unbounded
existing leaf, changing programs or launch settings, or being unable to read
a current value keeps the usual approval requirements. `config.plan` and
`config.plan_get` can report `tightening_only: true` outside the approval digest.
The flag describes the change, not whether the caller can apply without a
prompt. For an eligible request from the trusted desktop, the daemon checks
eligibility again at apply and skips Verify it's you. It records
`presence_skipped: "tightening_only"` alongside the `attested_desktop` channel
in retained history and status. Pruned history does not keep the presence
reason. No other channel gets the tightening-only exception.

The same channel also skips Verify it's you when every changed setting is
[ordinary](#settings-that-never-ask) by the approved declaration, or ordinary
ones change together with tightening ones. History then has `presence_skipped:
"ordinary_settings"`. One setting that is neither makes the whole plan ask. Under
`prompt_always` an ordinary change asks, too.

`config.plan`, `config.plan_level`, `config.plan_level_all` and `config.plan_get`
can also return `view.field_directions` (on each view in a level plan's `plans`). The
array is in `plan.changeset.fields` order and each row repeats the field's
`module_id`, `path` (JSON pointer) and `project_id` when present. Its `direction`
is `ordinary` if the approved declaration says so with `x-ck-guards: false`,
`tightens` if that field alone moves within the schema's tightening bound or
ordering, `loosens` if only the reverse does, and `unknown` otherwise. Unbounded,
missing, null, credential and opaque values are not classified. An absent or
empty array means directions were not computed. These labels are outside the
signed plan and do not affect approval eligibility or the plan digest.

**A plan's changes in words.** `view.field_texts` comes with the same operations
and in the same order: one row for each entry of `plan.changeset.fields`, so that
an app without settings pages can say what changes.

```json
{"module_id": "demo", "path": "/search/wait", "module_name": "Example Tools",
 "title": "Waiting time", "from": "30 min", "to": "2 h 15 min"}
```

`project_id` is there when the change has one. `module_name` is the plain name
that the module declares (`display_name`), or its id. `title` is the setting's
title. Where two settings of one module would read the same, the title of their
section comes first (`Search: Enabled`). An entry of a map is named after the
entry (`Fable's limit`), and a setting without a title after its path (`rerank
candidates`). The values read like this:

| Setting | Text |
| --- | --- |
| no value | `not set` |
| yes or no | `On`, `Off` |
| `duration` | `30 min`, `2 h 15 min`, `1 day` |
| `bytes` | `4 GB`, counted by 1024, and never rounded |
| `percent` | `80 %` |
| another number | `50` |
| a choice | its declared title, else the value |
| `schedule` | `Off`, `Every day at 03:00`, else the cron line |
| text, a path, a model or project id | the text, cut after 80 characters with `…`, or `empty` |
| a list of texts or numbers | its entries, as many as fit in 80 characters: `a.example, b.example and 4 more` |
| another list, a map, free JSON | `3 entries` |
| `credential_ref`, or anything else that its schema marks as secret | `a saved key`, and nothing else about it |

Titles come from a module and values from a file, so nobody has checked what they
say. The service makes each text one line of at most 120 characters, turns line
breaks into spaces, and puts `?` for characters that can't be seen or that change
the direction of the text. Show the texts as plain text, never as markup.

The texts are outside the plan and its digest. Whoever shows them must also show
the path and the plain values when the person asks for them, because only those
are what the person approves. Two long texts or lists can differ after the cut,
and two maps can have the same number of entries.

An absent or empty list means that the texts were not computed. A plan that is
too large to be delivered with them comes without them. The rows are always all
there or none.

**The phone card.** The `consent/v1` request to Connected Devices has the optional
members `field_directions` and `field_texts` beside `plan`, with the same rows.
`plan_digest` doesn't cover them. Each list has exactly one row for every change,
in the plan's order, or is absent. The service leaves a list out when it would
take more than 16 KB. A sample is `consent-request-field-texts.json` in
[`vectors/config-settings-v1/`](../vectors/config-settings-v1/README.md), and
`plan-field-texts.json` there is the same plan as an app reads it.

`settings_changes` is read before applying the plan. It governs explicit
settings edits on a stamped store, not stamp, unstamp, rollback, recovery,
capture plans, hand-edit approval cards, `subc.jsonc` changes,
or plans that admit a declaration or change a program. `prompt_always` removes
the tightening-only exception except for genuine tightening-only level plans
applied unchanged from an attested desktop channel. `no_prompt` lets eligible
user-layer-only edits apply without a check, from the terminal as well as an
attested desktop channel. Project and workspace edits keep the
`prompt_loosening` rule under `no_prompt`. Desktop-only plans still require the
desktop channel. No approval exemption replaces the plan's admission or
freshness checks.

A stamped commit that skips the check because of `no_prompt` records
`approval_channel: "no_check_by_setting"` with
`presence_skipped: "settings_no_prompt"`. If a check did run, history records
the actual channel. Older `subc-control` readers cannot decode a history that
contains `no_check_by_setting`. Current readers decode unknown channels as
`unrecognized`; a store containing one in retained history can still serve
reads but refuses writes and new edit plans, to avoid rewriting that history.

If the service's own card for the same digest is out, `config.apply` still asks at
this computer. The card stands meanwhile: a yes here takes it away, and after a no
here it can still be answered. Where nobody can be asked at this computer,
`config.apply` returns `config_approval_pending` with `detail.digest`. For the card
of a project's own file it always does. An explicit apply for another digest
withdraws the card before it asks, and the service files the card again if its
change still waits. An automatic request
does not replace an explicit approval. A revert that preserves a
concurrent save may return `config_changed_since_review` with
`detail.recovery_path`; the same recovery entry is shown in status under
`settings_recovery_copies`. An asynchronous phone decline reports the path in
status rather than changing the consent reply.

A successful `config.revert` returns `files`, with one `{path, status}` row
per file, even for a one-file plan. A refusal keeps the first failure's code,
message and detail and adds `detail.files` with every file's outcome. A row's
`status` is `restored` or `refused`; a refused row has its own `code`,
`message`, and optional `detail` such as `recovery_path`. Files processed
before or after a refusal may still be restored.

Decline and revert keep moved-aside settings in the daemon's owner-only
`settings-recovery` directory until you remove them. In the stamped status,
`settings_recovery_copies` shows the newest 50 copies actually on disk, whether
they are routine archive copies or hidden `.declined-` copies left beside
settings on another filesystem. `settings_recovery_copy_count` reports the
total when nonzero. The inventory survives daemon restarts. Both members are
omitted when `config.status` reports `state: "unstamped"`.
If a settings folder is temporarily inaccessible or its mount has changed,
its recorded copy remains in the inventory until absence can be verified.

If a decline could not restore a file, the newest kept digest owns that path.
An older multi-file digest remains usable for paths it still owns. Revert or
Decline reports `settings_restore_superseded` for any path it no longer owns
and leaves that file alone.
The daemon keeps at most 64 settings files with a declined change it could not
restore, each waiting for a retry with its digest. Decline still tries to
restore a new file when all 64 are in use. If that restore fails and the file
cannot be kept, it returns
`settings_keep_limit` and retains the original per-file refusal details.
Recreating a settings file without a recorded mode caps its
Unix permissions to a sibling settings file's mode, or to `0644` if there is
no sibling, without overriding umask or directory restrictions. On macOS the
folder's inheritable access-control list (ACL) applies just as it does to a
file you create there.
Windows uses the inherited security descriptor in this case.

#### Answering a command's settings question on a paired device

When `config.apply` can ask about just settings with a short Verify it's you
question, it also sends the same question to your paired devices through
[Any-device presence](#any-device-presence). The first yes or no decides, and
the other prompts are withdrawn. If this computer can't show the question,
including when its previous OS prompt is stuck, your devices can still answer
through a ready relay. Questions longer than the device request's 200-character
limit stay on this computer. A request from Connected Devices or a connection
with a paired-device route isn't sent back to devices.

This doesn't change how turning Settings protection on or off, changing a
module's program or launch entry, changing Connected Devices or the proxy, or
reviewing a plan is approved. A device answer to the short question is not a
settings card. The approval is recorded as `os_prompt`, with the answering
device in the activity ledger. The service still checks that nothing changed
after the question was asked before it applies the plan.

#### One card for changed settings files

While settings approval is on, the service watches the settings files. A change
that nobody approved has no effect until a person approves it on a card on a
paired device. The files it watches are the service's own (`daemon.jsonc`), those
of the modules, and those of workspaces. `subc.jsonc` never gets a card. Neither does
a project's own file get this one: a Fonso's change there gets
[a card of the project](#the-card-for-a-projects-own-files), and any other change is
only named by `config.status`, see [below](#a-projects-file-that-waits).

- **One quiet time for all files.** The card comes 30 seconds after the last
  change in any of them, and at the latest 5 minutes after the first change that
  isn't on a card yet.
- **It holds everything that waits.** An invalid file is reported in
  `status.file_errors` and left out. A plan without rows gets no card
  on its own but still appears in `config.status`. A change that a paired device
  can't approve is also left out. `pending_settings_card_reason` says then what is needed:
  `approve this change in Alfonso on this computer`, or
  `too many changes for the phone card` for one module with more than 64 changes.
  `pending_settings_card_code` has the same as a code (from daemon 0.83.1):
  `only_this_computer`, `too_many_changes`, or `no_approving_device` for the case below.
- **Without a device that can take the card** (`no approving device to send the card to`),
  the service keeps the plan for this computer. `pending_plan` in the rows of
  `config.modules` and `config.watch` names it, `config.plan_get` returns it with
  `settings_file_change`, and `config.apply` and `config.revert` take it. It holds
  everything that waits, stays for as long as the change does, and a new one takes
  its place when another file changes. From daemon 0.79.1; before it, no row named a
  plan then, and an app could show nothing.
- **At most 64 changes** fit on a card. If more wait, as many modules as fit go on
  the first one, those that waited longest first. The others follow when it is
  decided.
- **While a card is out,** a change in a file on it withdraws it at once. A change
  in another file leaves it alone. When nothing has changed for two minutes (at
  the latest after five), a new card with everything takes its place. There is
  never more than one of this kind. After three cards are taken back within an hour,
  the next card waits for ten full minutes without another write.
- **A "no" puts the approved bytes back** for the files on the card. A change made
  after the card was filed stays and gets its own turn. An explicit "no" to
  `ck config apply` instead takes the card down without writing the files; those
  contents stay pending without another card until the file changes or the service restarts.
- **Another approval, or another version of a module,** makes the service look at
  every file again, except those on the card and those that a person said no to. A
  value that the running version of a module refused then gets its card if the new
  version takes it. If not, it's refused again without a card, and the error stays
  in `status.file_errors` all the time. A file that says what is approved now
  settles without a word.
- **No answer is no "no".** The files stay as they are and the change goes on
  waiting. How long a card stays, and when the service asks again, is under
  [Approval cards on a paired device](#approval-cards-on-a-paired-device).

#### Who changed a settings file

The service sees that a file changed, not who changed it. Agent Foundational Toolkit knows it for
every Fonso, so it tells the service with `config.edit_note`:

```json
{"op": "config.edit_note", "path": "/home/you/.config/cortexkit/aft.jsonc",
 "before": "sha256:…", "after": "sha256:…", "by": "tool",
 "agent_id": "agent_…", "worker": false, "description": "Raise the output limit"}
```

- `path` is the file's absolute path, spelled as in `view.settings_file_change.files`.
- `before` and `after` are the SHA-256 of the file's bytes around the change, or
  `null` where there was no file. Both must be there.
- `by` is `tool` for a write, edit, move, delete or undo with a file tool, which is
  exact. It is `command` for a command: the file changed while it ran, and nobody
  knows more than that.
- `agent_id` is the Fonso's id. It is absent for a quick session. `worker: true`
  means that a worker of this Fonso did it.
- `description` is optional: the command's own description, in the Fonso's words. The
  service keeps one line of at most 300 characters and drops control characters.

Only the Agent Foundational Toolkit may send it (`reserved:aft`), others get `caller_forbidden`. The op
stands in the `HELLO_ACK`'s list of operations. A service that doesn't list it, such as the
one in core 0.25.43, doesn't know it yet, and its plans name nobody. The reply is
`{"op": "config.edit_note", "recorded": true}`, or `false` for a file that the service
doesn't watch and for a note that changes nothing. It watches the files that can get
[a card](#one-card-for-changed-settings-files), those in the folders of accepted projects
too, and `subc.jsonc`, and none while
settings approval is off. Notes may come late and in any
order. For the file of a workspace or project, the service first asks for the list of
projects, which can take ten seconds. The connection's other requests don't wait for that. If 16 such notes of
a connection wait already, the next one gets `config_busy` and isn't kept.

The service keeps the last 64 notes for each file, and at most about 1 MB for all files
together, in memory only. The notes about a file go when its change is decided: it was
approved, or the file was put back to what is approved after a "no" or with
`config.revert`. They also go when the file is no longer watched, and all go when settings
approval ends.

**From notes to names.** For a changed file the service starts at the approved bytes
and follows the notes from `before` to `after`. If they lead to what lies there now,
it names everybody whose note is on such a way, and nobody else. If they
don't, it follows them back from what lies there now as far as they go, names those,
and says that somebody else changed it, too. After a restart of the service, no name is
known, except for a project's file whose [card](#the-card-for-a-projects-own-files) is
still due.

So a name says who wrote these bytes with a tool or a command, as far as the service was
told. It is no proof that nobody else had a part in it: a person who undoes a Fonso's
change by hand and then makes the same one again leaves the same bytes, and the plan names
the Fonso.

A plan for changed settings files then has more optional members. `authors` and
`field_authors` are in `config.plan`, in `config.plan_get` and on the phone card:

```json
"authors": [
  {"agent_id": "agent_…", "by": "tool"},
  {"agent_id": "agent_…", "by": "command", "worker": true, "description": "Tidy the settings"}],
"field_authors": [{"authors": [0, 1]}, {"authors": [0], "others": true}, {"others": true}]
```

A change of `subc.jsonc` isn't one of the plan's `fields`, so it has a row of its own,
`service_file_authors`. It's in the plan only, because such a change never gets the
phone card:

```json
"service_file_authors": {"authors": [0], "others": true}
```

- `field_authors` has one row for every change, in the plan's order. The numbers point
  into `authors`. A row names everybody who changed the change's file, because a file
  is all that a note is about.
- `service_file_authors` is there only when the plan changes `subc.jsonc` and an author
  of that change is known.
- Every author in `authors` is named by at least one row. The service leaves out an
  author that no row names, and on the phone card those of `subc.jsonc` only.
- `others: true` means that a person, a program, or somebody unknown changed the file, too.
  Without it, the notes explain the whole change. A plan about which
  nothing at all is known has none of the three members.
- For an author with `by: "command"`, say that the file changed while a command of
  that Fonso ran, not that the Fonso changed it.
- `description` is what the Fonso wrote. Show it as a quotation. It can say anything.
- None of them is part of the plan's digest or of what a person signs. The phone card
  has neither `authors` nor `field_authors` when one of them would take more than
  16 KB, because neither says anything without the other.
- A name that comes after the phone card was filed shows in `config.plan_get`, but the
  card isn't filed again for a name alone.

Samples are `edit-note.*.json`, `plan-authors.json`, `plan-service-file-authors.json`
and `consent-request-authors.json` in
[`vectors/config-settings-v1/`](../vectors/config-settings-v1/README.md).

`status.pending_proposals` follows the files. It counts a change only while a file
says something else than the approved one, so nothing waits once the file is put
back, and a card for only that change is withdrawn. A change of comments or layout
alone has no effect and doesn't count.

`config.plan_get` returns the card's plan with the display-only member
`view.settings_file_change` with `label` and `files`, and optionally with
`view.settings_first_changed_ms` and `view.settings_last_changed_ms`, the times at
which the service saw the first and the last change on the card. It leaves out a
time that it can't know, for example of a change made before it started. A plan that a new card replaced is gone:
`config.apply` of its digest is refused with `plan_unknown`.

#### A project's file that waits

While settings protection is on, a project's settings file counts as it was last
approved. When somebody changes it, for example by pulling a commit, nothing comes
into effect. A card is filed only when a Fonso made the change, see
[below](#the-card-for-a-projects-own-files). A project without any approved settings of its
own uses those of the whole computer.

From service 0.75.3, `config.status` lists such files without anybody asking for a
plan first:

```json
{"pending_proposals": 1,
 "waiting_project_files": [
   {"module_id": "prefrontal", "project_id": "pj-1",
    "path": "/home/me/app/.cortexkit/prefrontal.jsonc"}]}
```

- The member is absent when nothing waits. A removed file is listed when settings
  were approved for it. A change of comments or layout alone isn't. A file that
  can't be used is in `file_errors` instead.
- `pending_proposals` counts all of them as one change, beside the one for the
  files that a card can hold and the one for each program.
- `config.modules` and `config.watch` with projects show the same per row: `status`
  is `pending_proposal`.
- To approve them, ask for `config.plan` without `edits`. It holds every changed
  file, those of the computer and its workspaces too.

A changed file doesn't stand in the way of the person's own edits. An edit starts
from the approved settings, so its plan names only the edited settings, and a yes
brings nothing else of the file into effect. The service writes the new values into
the file as it is, and the rest of the change goes on waiting. Where the file has
another value for an edited setting, the person's value replaces it.

#### The card for a project's own files

A Fonso's change in a project's settings file gets a card of its own, apart from the one
for personal and workspace files. The two mean something else with "no": there the
service puts the approved settings back, and here it never writes into the project.

- **Only a Fonso's change.** The card comes when a file waits and a
  [note](#who-changed-a-settings-file) names exactly the contents that it has now. A
  change from a commit, a pull, another branch or an editor has no such note. When
  somebody else changed the file as well, the card's author rows say so with `others`.
- **One card for each project.** It holds every module of the project whose waiting
  contents a Fonso wrote, and never a file of another kind. The times are those of
  [the other card](#one-card-for-changed-settings-files): 30 seconds after the last
  change of a file that would be on it, and two minutes while a card of this project is
   out. Only one project card is out at a time; after eight hours without an answer,
   it goes to the back of the queue if another project's card is ready. The ready card
   replaces it without ringing again, except when the personal and workspace card is also out.
- **A module that isn't running or refuses its file** is left out. When nothing is left,
  no card comes.
- **The answers in words.** The request has [`answers` and
  `note`](#approval-cards-on-a-paired-device), because a surface's usual words say that
  "no" puts the files back.
- **`approved`** approves exactly the contents on the card, as `config.apply` of a plan
  for these files does. Everything else in the project goes on waiting.
- **`declined`** keeps what was approved before. The file stays as it is, its new values
  have no effect, and `waiting_project_files` goes on naming it. The plan is gone:
  nothing failed, so no digest is kept for another try. The same contents of the same
  file aren't asked about again, also after a restart of the service or a switch to
  another branch and back. Other contents that a Fonso writes are.
- **A card that is over is withdrawn:** when a file on it changes, when its contents are
  approved elsewhere, when settings protection goes off, and when the project is removed
  or no longer accepted. After another approval, the service files the card again at once.
- **Beside the other card.** Both can be out at the same time. A person's own
  `config.apply` withdraws the card for personal and workspace files only. `config.apply`
  of the plan on a project's card is refused with `config_approval_pending` while the
  card is out.

`config.plan_get` returns the plan of the card with `view.settings_file_change`, in which
each file has the `layer` `project`. The settings of Connected Devices in a project
(`callosum.jsonc`) never get a card, because they say who may approve.

The service remembers for at most 256 changed files of all projects together that a card is
still due or that the person kept the approved settings. For each it stores the project, the
module, the digest of the contents, who changed it and which of the two it is, in
`project-settings-cards.json` in its data folder, for the owner only. A row that is due goes
when the file has other contents that nobody noted. Every row goes when its contents are
approved, when the project is gone, and when settings protection goes off. The file decides
about cards and never about which settings count, so a damaged one is the same as none.

Samples are `project-settings-card.*.json` in
[`vectors/config-settings-v1/`](../vectors/config-settings-v1/README.md).

#### Changes from a module's process

The service decides from facts of the operating system whether a caller belongs to
one of its modules, never from the request:

- a module's own connection to the service always does;
- on Windows, a process in a module's job object does;
- on Linux, a process in a module's control group does, or one whose chain of
  parents leads to a module;
- on macOS, a process does if macOS holds a module responsible for it, or if its
  chain of parents leads to one;
- a process that can't be placed does, too: it has ended, a lookup failed, or its
  chain ends at init without a terminal or a login session on the way;
- the trusted Alfonso app never does, and neither does a program that it started,
  such as `ck`. The service must recognise the app at that moment, by a live
  connection of the same process. On macOS it's enough that the app is responsible
  for the program. If a module's process stands between the program and the app,
  the program is the module's.

This only chooses how the person is asked. The approval itself protects the
settings in both cases.

**`config.apply` from such a caller** asks nobody to verify while settings
approval is on, also with `settings_changes: "no_prompt"`. The service writes the
plan's edits into the settings files, next to other changes that wait there and
with comments and layout kept, and drops the plan. A plan without edits already
describes what is in the files, so it is only dropped. The reply is a success:

```json
{"op":"config.apply","applied":false,"waiting":true,"message":"This change waits for approval. …"}
```

It has no `generation`, so a client that doesn't know it can't take the change for
applied. The files then get the card that is described above.

One card holds at most 64 settings. A plan whose edits change more is refused with
`approval_plan_too_large` before anything is written, and the message says how
many settings the plan changes. Make a plan for fewer settings at a time.

Where no card would come for all of the plan, the service never answers this way
and asks at this computer, as it asks everybody, and the question names the
program: for a project's own file, `subc.jsonc`, the settings of
Connected Devices, and on a computer without Connected Devices or with approval
on paired devices switched off. That holds with `settings_changes: "no_prompt"`,
too, which lets only a person's own changes apply without a question.

**`person_only`** refuses `config.unstamp` and `config.rollback` from such a caller,
the recovery unstamp included, before anything is shown to a person. An apply of a
plan that turns settings approval on or off, or goes back to earlier settings, is
refused in the same way, with one exception: a plan that turns it on for a
[standard installation](#turning-settings-protection-on-without-a-question) asks nobody, so anybody may apply it.
`config.stamp` itself is answered, because it only makes a plan. This holds with settings approval off, too. If the caller is an Alfonso that
isn't a released one, such as a build that the person trusted with `ck app trust`,
`detail.reason` is `app_not_released`, and the message says what helps. For any
other caller there is no `detail`. Such an Alfonso is refused in the same way when
it applies a plan that only describes changes which already wait in the files: a
person who presses Approve there must not hear that the change waits. The plan
stays as it is.
Everything else works as for every other caller while approval is off.

Samples are `apply-waiting.json`, `unstamp-person-only.json` and
`unstamp-app-not-released.json` in `vectors/config-settings-v1/`.

#### Safety-level reads, answer state and plans

The standalone client requests `{"op":"config.safety_levels"}` and
`{"op":"config.plan_level","level":"careful"}` and `config.plan_level_all`
are not listed in `subc_ops`.
`level` is one of `open`, `balanced`, `careful` or `locked`. Both operations
use the marked settings of `daemon` and modules with currently admitted
declarations. On a stamped store they use approved marks, not declarations
awaiting approval. A setting is excluded if its own platform restriction or
an enclosing group's excludes this system. In store recovery both operations
return `config_gated`.

`config.safety_levels` replies with `stamped`, `entries`, `matches`, `nearest`
and `differs`. Each entry carries `module_id`, `display_name` (or the module id
if no name is known), JSON pointer `path`, `levels` (a map of level names to
`{value, line}`), `current`, `matched_levels`, and optionally `file_error` and
`delivery_pending`. Entries are ordered with `daemon` first, then by display
name, module id and path. `current` is the declared default overlaid by the
user layer, never the workspace or project layer. On a stamped store it uses
the approved layer, even if `delivery_pending: true` says the module still
runs the previous value. An unset value without a default is `null`. With a
file error, `current` is the last active value, if available, or `null`.

On a daemon whose `server.describe` `subc_ops` lists `config.safety_question`, an
owner-local client may send `{"op":"config.safety_question"}` on channel 0.
The reply contains `asked`, true if the daemon's per-user data directory
contains the `safety-level-asked` marker, and `texts`, which maps each level name to a card with
`sentence` (a short description), `nutshell` (a list of summary lines), and
`headline` (an ordered list of `{module_id, path}` keys to display first).
Some lines hold only with Settings protection on, such as "Lowering it asks you
to verify it's you". While it's off, the service answers with other words there,
and the lines of `/settings_changes` in `config.safety_levels` begin with "With
settings protection on". Read the texts again after protection went on or off.
Newer replies also include `default` (the preset for a new computer, `"balanced"`)
and `never_changes` (an ordered list of plain sentences about protections that
hold at every level). Clients may omit this copy when those members are absent.
The daemon filters headline keys using the same settings snapshot as a safety-level
read. Reading the question does not change settings or prompt for approval.

On a daemon whose `server.describe` `subc_ops` lists `config.safety_asked`, an
owner-local client may send `{"op":"config.safety_asked"}` on channel 0. The
daemon creates the marker with owner-only access if it does not exist, then
replies `{"op":"config.safety_asked","asked":true}`. This is idempotent and
does not prompt for approval or change settings.

Use the daemon's `matched_levels` to decide which entries are unchanged. The
daemon compares numbers numerically and `subset_only` arrays as sets; entries
with a file error match no levels. A level matches if at least one entry sets
it and every entry that sets it matches its value. `matches` names the safest
matching level. If none matches, `matches` is
`null`, `nearest` names the level with the fewest differing entries (safer wins
ties), and `differs` lists those entries as `{module_id, path}` in entry order.
When a level matches, `nearest` is `null` and `differs` is empty. Show all
`file_error` entries even if they do not affect the reported level.

Each preset cell in `entries[].levels` can include a `direction` relative to
`current`: `same` for a match, `tightens` or `loosens` for a move along the
setting's schema bound or ordering, and `unknown` when the values cannot be
compared (for example, an unbounded setting, missing or null current value,
or a file error). For a preview, a change to a level is tightening-only exactly
when every differing entry that sets that level has `direction: "tightens"`.
An absent direction is not evidence of tightening. This test describes the
preview's value changes, not approval eligibility: the daemon still checks
the complete plan and active settings before applying it.

`config.plan_level` returns `plans`, a list of the same view shape as
`config.plan`. It plans only entries that set the requested level and either
do not match it or carry `file_error`. With no edits or refusals,
`plans` is empty. A stamped store gets one plan for the changes, committed as
one generation. If a module refuses review or its touched file causes a
refusal, the service leaves that module out of the changes. A stamped batch
has at most one entry with refusals. Identify the refusal-only entry by its
`refusals` member and empty `plan.changeset.fields`, not by its position.
A refusal of the `daemon` settings or one not tied to a module still refuses
the whole plan. After applying, read `config.safety_levels`. If `nearest` names
the applied level, `differs` lists what still differs. Otherwise, check
`matched_levels` on the entries that set the applied level.
An unstamped store gets one plan per touched file, in entry order.

The batch is registered all at once or not at all. `config_busy` leaves
existing plans pending. A touched invalid file or an unapproved edit in a
touched file causes a refusal, except that an invalid approved `daemon` layer
can be replaced as a whole. An unrelated hand edit remains pending. If a
touched file changes after planning, apply stops with
`config_changed_since_review`.

Use `{"op":"config.plan_level_all","level":"careful"}` when someone chooses a
level. It returns `{"op":"config.plan_level_all","plans":[...]}` with the same
batch and approval rules. It also writes down matching values that come from
defaults so that a later change of a default doesn't change the chosen level.
It leaves matching fleet values alone. Use `config.plan_level` for differences
only, or when an older service answers `unknown_control_op` to the new request.
A service that supports the new request advertises `config-level-all/v1`.

Each new view has `level_written` with the preset name, for display only. It
doesn't enter the digest. If both operations produce the same plan,
`config.plan_get` returns the retained view, which may omit `level_written`.
Keep rows with equal old and new values in the digest-bound plan; they record
writing the value from `default` to `user`. They are not changes to list for a
person. `field_texts` still has a row for each of them, in field order.

A plan with refusals can't be applied. If it also has changed fields, or if
every plan has refusals, apply none. Otherwise discard the plans with refusals,
tell the person which modules keep their settings because of them, and send
`config.apply` with the `digest` of each of the others in order, stopping at the
first failure. Discard unapplied
plans with `config.plan_discard {digest}`. Two callers planning the same edits
from the same base share a pending digest; discarding it removes it for both.
An unstamped partial apply leaves earlier files written, so re-read the level
to report the result.

The daemon puts the preset name in `plan.changeset.apply_plan.level_plan`,
which enters the plan digest and is retained in history for a committed plan.
It is not the current level: `apply_plan.level_before` says which one was in
force when the plan was made (`{"matches": "careful", "nearest": null}`, or
`matches: null` and the closest one when settings were changed by hand).
Clients cannot supply `level_plan` in a request.
A new `config.plan` with the same edits is an ordinary plan and gets no
level-plan approval exemption. An unknown digest fails with `plan_unknown`
without a prompt.

**Several edits of one file.** The edits of one plan that go into the same file are
checked together, after the last of them, so a client may set an object whose members
are all required one member at a time. If the result isn't valid in a user file, each
edit is checked by itself, in the plan's order, and `refusals` names those that aren't
valid there.

When an edit replaces a group with a compatible object, unused descendants in
the user or workspace file stay on disk but do not count. Removing the group
or setting a list anew replaces the whole piece, including any unused list-item members.

**Project-tuple plans.** A capture plan (`config.plan` without `edits`) checks
registered roots for external changes. An edit names `layer: "workspace"`
and a `workspace_id` or member `project_id`, or names `layer: "project"` and
`project_id`. A workspace edit covers every project that reads the file, even
if some projects read the physical file as a project layer. Stamped edits start
from approved bytes. They neither adopt nor overwrite a separate, unapproved
disk change. The daemon computes each candidate `(module_id, project_id)` view
from its ordered layers, and builds the list of changed fields itself. The
module's `config.review` reply decides only whether to refuse: any entry in
`refusals` stops the plan. The daemon ignores the reply's `fields`, so a module
may send an empty list (from daemon 0.68.24; an older daemon refuses the plan as
`module_review_invalid` unless `fields` equals its own list). Project review snapshots carry `project_id`, including during the first
review when `base` is `null`; the workspace snapshot also carries `workspace_id`.
In that first plan the daemon's list compares with the approved settings of the whole
computer, because they are what the module uses in the project until then (from daemon
0.75.3; before it, the list named every setting of the module).
The plan binds exactly the changed tuples, including ones whose layer bytes or
cutoffs change without an effective field delta.

Settings module rows (`config.modules`, `config.watch`) and `config.show` carry
`pending_plan` only for a capture plan of changed files: the newest plan without
`edits` that targets that `(module_id, project_id)` and can still be approved.
A plan that turns Settings protection on or off isn't named (from daemon 0.79.1;
before it, such a plan stood on every row, also after it was superseded, so a
client takes the digest only from a row whose `status` is `pending_proposal`). An edit plan, from this client or any
other, never appears there; a client keeps the digest from its own `config.plan`
reply. A capture and an edit plan never share a digest: only an edit plan's
changeset carries `apply_plan.edit_plan` (its write-back), and the whole
changeset is in the digest. Likewise, `config.status` carries
`pending_settings_card` only for a card the daemon filed itself for changed
settings files, never for a client's own plan. An explicit `config.apply` of
another settings digest withdraws that card, clears the field and discards the
daemon's capture plan, unless the plan is kept after a refused decline or is
restoring a file.

Before apply the daemon takes a fresh registry snapshot of affected readers and
rechecks their membership, roots, and the reviewed files. Changes in that set
refuse the apply with `config_changed_since_review`; unrelated registry changes
do not. `config.show` returns the same module-wide `base_generation` token with
or without `project_id`; approval of any tuple advances that token at commit,
not at ACK. On stamped installs, approval commits to the store before file
write-back. Reconciliation adopts a late write only if the current bytes match
the newest intent. Unstamped edits apply directly and can touch only one physical
file.

**An approved edit always reaches its file.** The user's file or a workspace's or
project's file may hold other changes that nobody approved yet. The approved
values are written next to them, with comments and layout kept. The other changes
stay as they are, still wait, and the next card lists only them. If such a change
is about the same setting, the newest approval counts and the file gets the
approved value. A setting that somebody changed in the file after the edit was
planned keeps that value and waits for its own approval. Only a safety-level plan
still refuses a file with other changes (`file_has_unapplied_edits`).

If the write fails, for example on a full disk, or the daemon ends before it, the
row reports `write_back_behind`. The daemon repeats the write by itself, also
after later approvals and without an open settings page, and makes no card from
that user or workspace file before it succeeded. A project's own file, which gets
no card, isn't written later.

**Modules that don't run.** Only the module itself can check its settings, in
`config.review`. A capture plan therefore leaves out the changed files of a module
that isn't running, its user file and its files in projects and workspaces, and
goes on with the rest. `view.waiting_modules` names each such module:

```json
"waiting_modules": [{"module_id": "occipital", "name": "Chat Views", "state": "off",
  "files": ["/home/example/.config/cortexkit/occipital.jsonc"],
  "message": "Chat Views is off, so its changed settings wait until it runs again."}]
```

- `state` is `off`, `stopped`, `failed`, `starting`, or `not_running` where the
  service doesn't know more. More can follow, so show `message`.
- Applying the plan changes nothing about these files. The content approved last
  stays in force, also if the module starts before the plan is applied. The change
  keeps waiting, and the next plan has it once the module runs.
- If nothing else changed, the view has `"nothing_to_approve": true`. From service
  0.75.7 that also holds without `waiting_modules`, when files were written again
  with the same content. The service then keeps no plan: `config.apply` of its
  digest answers `plan_unknown` and asks nobody.
- A module that runs and refuses the change, answers too late or gives an answer
  that can't be used still stops the whole plan, with `module_review_refused`,
  `config_review_timeout`, `module_review_invalid` or `module_review_unavailable`.
- The cards that the service files itself leave out the same files: the change of a
  module that doesn't run gets one when the module runs again.
- Only the plan of changed files, a `config.plan` without `edits`, can have
  `waiting_modules`. An edit plan never has it: it holds the change that was asked
  for and nothing about other modules' files.
- Edit plans and the plans of `config.stamp` and `config.rollback` leave nothing
  out. They fail with `module_review_unavailable` if they need a module that
  doesn't run.
- The plan of `config.unstamp` asks no module. Without Settings protection the
  files count as they are, so a module that is off, or that would refuse its file,
  can't keep protection on. A file that isn't valid JSON still stops the plan, with
  the file's path.

Both members are for display and outside the digest, and an older service has
neither. Samples are `plan-waiting-module.json` and `plan-nothing-to-approve.json`
in [`vectors/config-settings-v1/`](../vectors/config-settings-v1/README.md).

**What an edit plan shows.** A client that reviews an edit plan can rely on
these members of `plan.changeset`. They are inside the digest. The samples in
`vectors/config-settings-v1/` show user (`plan-edit.json`), workspace
(`project-plan-edit.json`) and project edits (`project-plan-edit-project.json`
and `project-plan-edit-project-remove.json`).

- `fields` has one row for each path where the effective value or its source
  layer differs between the reviewed views. A row carries `module_id`,
  `project_id` (for a project view), `path`, `old`, `new`, `old_source` and
  `new_source`. `old` and `new` are `{"kind": "value", "value": ...}`, with
  `null` for an absent side, or `{"kind": "redacted", "digest": ...}` for a
  secret.
  Setting a value equal to the inherited one still gives a row: the values
  are equal and the source changes. An edit that a higher layer shadows in
  every reviewed view changes nothing that view shows, so it gives no row for
  that view. On a stamped install, a workspace edit that every project
  reading that workspace file overrides has no field rows at all. Its plan
  still lists the file write in `apply_plan.project_file_approvals`, each
  reading project in `affected_projects`, and each changed
  `(module, project)` pair in `apply_plan.tuple_targets`. A missing row does
  not tell a client why it is missing.
- Rows follow the settings tree down to the leaves of objects and map entries.
  Map keys are escaped as JSON pointer segments (`~0`, `~1`). An array is one
  row with the whole old and new array, so a reorder, an insert or a removal
  is one row. An empty object, an opaque `x-ck-kind: "json"` value and a lone
  `vault_ref` object are each one row at their own path.
- `apply_plan.edit_plan.write_back` lists each user-layer file the plan writes:
  `module_id`, `path`, `expected` (the state the file must still be in) and
  `candidate_digest` (the bytes the apply writes).
- `apply_plan.project_file_approvals` lists each workspace or project file the
  plan approves, with `target.module`, `target.layer` and `target.workspace_id`
  or `target.project_id`. `operation` is `write` for an edit (`set` or `remove`),
  staged in [`runtime_project_edits.rs`](../crates/subc-daemon/src/config_gate/runtime_project_edits.rs).
  `operation` is `adopt` only in a capture plan (no `edits`), staged in
  [`capture_plan.rs`](../crates/subc-daemon/src/config_gate/capture_plan.rs).
  Files of skipped projects and files held by a skipped project are not listed.
- Every edit plan built through review carries `apply_plan.edit_plan` as an
  object whose `write_back` is always an explicit array: it lists the
  user-layer files the plan writes and is empty when the edit writes no file
  through that path (a workspace or project edit still binds its files in
  `project_file_approvals`). Edit refusals found during review add
  `apply_plan.edit_refusals` alongside it. A project or workspace edit refused
  before any module review (`capture_refusal` in
  [`runtime_capture.rs`](../crates/subc-daemon/src/config_gate/runtime_capture.rs),
  `CapturePlan::refused_view`) instead returns a view whose whole `apply_plan`
  is `{"project_refusals": [...]}` with the same rows in `refusals` — see
  `project-plan-apply-kind.json` and `project-plan-credentials.json` in
  `vectors/config-settings-v1/`. That view is never stored, so nothing can be
  applied from it.

`subc_config::plan_member` classifies every top-level member of `apply_plan`
into one of three groups (`PlanMember`). A client that reviews a plan must
treat its top-level members according to this table:

| `apply_plan` member | Group | What a client must do |
| --- | --- | --- |
| `previous` | `Bookkeeping` | Nothing a person needs to see: the daemon's snapshot of the previous approved inputs. A card need not show it. |
| `snapshot` | `Bookkeeping` | Nothing a person needs to see: the daemon's snapshot of the candidate inputs. A card need not show it. |
| `reviewed_programs` | `Bookkeeping` | Daemon record of which program build's review this plan records. A card need not show it. |
| `edit_plan` | `Bookkeeping` | Daemon write-back intents (expected file state and candidate digest) bound to the digest; the changes a person reviews are in `fields`. A card need not show it. |
| `tuple_targets` | `Bookkeeping` | Daemon binding of the approved `(module, project)` tuples, also named in `affected_projects`. A card need not show it. |
| `project_approval_digests` | `Bookkeeping` | Daemon binding of each reviewed project tuple's digest. A card need not show it. |
| `fleet_records` | `Bookkeeping` | Daemon binding of held fleet records that apply rechecks. A card need not show it. |
| `level_before` | `Bookkeeping` | The safety level in force before a level plan, as `{"matches", "nearest"}` with the same meaning as in `config.safety_levels`. A card may use it to say "from Careful to Balanced"; without it, it names only the new level. |
| `policy_root_ledger` | `Bookkeeping` | Ledger write receipt that older daemons added to stored change sets after commit. New plans never write it. Kept classified so cards and readers of stored history still read those generations; a card need not show it. |
| `setting_notes` | `Bookkeeping` | What a module's update means for its settings, as in `notes` of `config.show`. Only generations that the daemon recorded itself for a release have it; a card never sees it on a pending plan. |
| `operation` | `Shown` | Say what kind of plan it is, or offer only declining: `stamp` switches Settings protection on, `unstamp` switches it off, `rollback` returns to an earlier version. A `change` needs no words of its own. The person who approves on another device didn't send the request, so the card has to tell them. |
| `rollback_to` | `Shown` | For a rollback, say which version it returns to, or offer only declining. `null` needs nothing. |
| `module_transitions` | `Shown` | Show how each module activates (restart, next start or live), or offer only declining. |
| `review` | `Shown` | `Shown` as a whole: show it, or offer only declining. Its own members belong to the reviewer and are not classified separately here. |
| `rollback_programs` | `Shown` | Show programs on disk that differ from the rollback target, or offer only declining. |
| `project_file_approvals` | `Shown` | Show the workspace or project files the plan approves, or offer only declining. When every project overrides a workspace setting, `fields` has no row, so this member is the only thing that says what is approved. |
| `level_plan` | `Shown` | Show the safety level the plan applies, or offer only declining. |
| `replaces_invalid_layer` | `Shown` | Show that the plan replaces an unreadable settings layer of `module_id`, or offer only declining. `file_error` is always a plain sentence for a person, never a piece of the broken settings file. |
| `edit_refusals` | `Refusal` | Never offer approval: the plan has refused edits and `config.apply` refuses it. |
| `project_refusals` | `Refusal` | Never offer approval: the edits were refused before review, the view is never stored, and `config.apply` cannot apply it. |
| `stamp_refusals` | `Refusal` | Never offer approval: daemon settings failed capture for a stamp and `config.apply` refuses it. |
| `rollback_refusals` | `Refusal` | Never offer approval: the rollback target holds unreadable daemon settings and `config.apply` refuses it. |

The rule for unknown names is strict: if a plan has any other top-level
`apply_plan` member (`plan_member` returns `None`), a card must offer only
declining, never approval.

**Root I/O and refusals.** Registry-root work uses four dedicated workers and
a FIFO queue of 16 jobs. Each root has at most one outstanding job. A single
10-second deadline covers queueing and execution; expired queued jobs never
start, and a worker running past its deadline stays charged until it returns.
`config.status` adds `root_io: {stuck_roots, charged_workers}` when a job is
stuck, with canonical root paths sorted. Bare user reads and delivery of
stored views do not wait on this pool.

Capture root failures appear in `view.skipped`, not `view.refusals`. A changed
file that a skipped project also reads is held for all readers until another
capture; independent changes can proceed. `skipped` notices do not change the
plan digest. In edit plans, path and root failures appear in the blocking
`view.refusals` instead (with `project_id` and `workspace_id` where applicable).

`config.status` reports refused settings files in `status.file_errors`, sorted
by `(module_id, project_id)`. Each row has `module_id`, `code`, and `message`;
project rows also have `project_id` and, when known, `workspace_id`. When the
daemon can identify a particular file, `path` names it and `layer` identifies
project or workspace files. As in `config.show`, `pointer` identifies a
single offending setting when known. A row without `layer` concerns the
module's own user settings file, or the combined settings if there is no `path`.
The list is omitted when empty. Like `config.show`, this one-shot read does not
apply the watch's save-settling grace. If project observations are incomplete, the reply
keeps any rows already read and adds `status.file_errors_incomplete` with a
`reason` such as `project_registry_unavailable` or `config_unavailable`. An
absent list with this marker does not mean all settings files are valid.
`ck config status` prints these diagnostics, including `layer` and `path`, in
both human and JSON output.

The daemon logs a user settings refusal once for unchanged file contents and
logs when the file passes validation again. An unstamped daemon observes edits
through its live user-file poll; a stamped daemon observes them through status
reads and project-aware watches. Validation alone does not approve a stamped
edit or change what the module runs on.

| Code | Meaning |
| --- | --- |
| `layer_symlink`, `layer_not_regular`, `layer_hardlinked` | A link, reparse point, non-regular file, or hard-linked file violates retained-root checks. |
| `layer_too_large` | A layer file exceeds 1 MiB. |
| `layer_root_invalid`, `layer_root_ambiguous` | The root is invalid, missing from the eligible set, or cannot be selected unambiguously. |
| `project_apply_kind_unsupported` | A workspace- or project-sourced field requires a non-live apply action. |
| `credential_layer_unsupported` | A workspace or project layer sets a section containing a credential reference field. Such sections are user-layer only. |
| `unknown_project`, `unknown_workspace`, `workspace_mismatch` | The selection is unregistered, the workspace has no eligible root or member, or the IDs disagree. |
| `edit_spans_files` | An unstamped edit plan touches more than one file. |
| `project_registry_unavailable` | The registry could not be consulted; an outage is not an empty registry. |
| `config_unavailable` | Required root I/O is unavailable (for example, the queue is full or the deadline elapsed), or the result of an unstamped write is unknown. A module's unstamped project `config.get` waits for a busy root until its root I/O deadline; edits can refuse a busy root immediately. |

Selection and availability failures in edit requests are `ERROR` frames.
Layer and field refusals are rows in the plan view. A malformed control body
still yields `invalid_control_body`, and invalid parameters yield `invalid_params`.

Approval of daemon entries is not live reconciliation. The intended activation
boundary is the next deliberate daemon start; status compares approved entries
with the supervisor's in-force configuration and reports known differences by
`module_id` and `entry` in `approved_but_inactive`. Sensitive values are
fingerprinted, not printed. A `restart_required: true` apply reply means the
applied generation includes such a deferred daemon configuration change, or a change
of `proxy` in `daemon.jsonc`, which each module gets at its next start.
A start uses the approved copy of `subc.jsonc`, so an edit that nobody approved
has no effect after a restart either.

**Which files wait for an approval.** While settings approval is on, a change to
one of these files in the configuration folder has no effect before a person
approves it: `subc.jsonc`, `daemon.jsonc`, and `<module_id>.jsonc` for every row
of `config.modules` with `gated: true`. Such a module gets its settings from the
service. Nothing else in that folder is held back: a module that declares no
settings, or a program outside the service such as a plugin of another app, reads
its own file as it stands. A program that drops a question of its own because the
service asks must check the name against these rows each time.

Unstamp validates the files before planning and, after approval, reconciles
them immediately as an Execute rescan would. It cancels proposals, keeps store
history and notifies opted-in modules whose served file view changed. See
[`operating-the-daemon.md`](operating-the-daemon.md#integrity-and-platform-limits)
for integrity modes, recovery and the stopped-daemon, data-home relocation,
keychain deletion, old-binary and program-identity platform gaps. In a release
daemon build, a trusted desktop release can approve both stamp and unstamp;
development and test desktop builds cannot. "Verify it's you" at the computer
approves an unstamp from any program of the user. The separate development-approval
switch does not enable release surfaces.

### Fleet-wide settings

A module opts a named setting into fleet-wide values with `"x-ck-fleet": true`
in its schema. A fleet value is a setting record signed by one of the person's
registered devices; every computer in the fleet verifies it and applies it as a
`fleet` layer below its own user settings, so this computer's own value wins.

**One unit per marked setting.** A marked setting takes either the fleet value
or this computer's own values, never a mix. When this computer's user,
workspace or project settings (for the project being viewed) set anything at or
under the marked setting, the fleet value is not used for it at all: the local
layers merge over the setting's defaults as they would without a fleet, and the
record reports `applied_overridden`. Otherwise the setting's value is the fleet
value merged over the setting's defaults, and the record reports `applied`. An
empty object sets nothing only where the object always exists (the defaults
hold it); an empty map entry, or an optional object without a default, is
created by the merge, so it counts as setting something. So a fleet value is valid
or invalid on its own, against the marked setting's schema, whatever else this
computer has, and this computer's settings never make a fleet value fail. An
app that edits one field of a setting that takes a fleet value writes a copy of
the shared value with the edit (see plan binding below). A schema may mark only
named settings, never a union variant, list item or map entry, and not under an
object with `dependencies`, `dependentRequired`, `dependentSchemas`, `if`/`then`/`else`,
`minProperties`, `maxProperties`, `enum` or `const`, so a marked setting's
validity never depends on a sibling. A mark is also refused on or above a
credential, a path (`x-ck-kind: "path"`) or a setting whose `x-ck-layers` leaves
out `user`: a fleet value is the same on every computer. A fleet-marked setting
may carry an `x-ck-bound` directional bound. Fleet changes ignore that bound:
the signed record is the approval, and each computer applies its value without
another prompt. For local edits, the bound is measured from the effective
value, which includes the fleet layer. The first local override of an inherited
fleet value is not tightening, even if it moves in the direction of the bound:
it adds a key to the local settings that already exists in the effective
settings. Later edits to the existing local value follow the bound. Removing
the local override keeps the usual approval requirements.
A required setting (named
in its parent's `required`, or `x-ck-required: true`) can be marked only when
it has a `default` of its own, so clearing the fleet value never leaves this
computer's settings without it.

**Planning.** `config.plan` with exactly one edit whose `layer` is `"fleet"`
plans a fleet value instead of a local change. `path` must be the marked
setting itself; `set` proposes a value and `remove: true` clears the fleet value
(each computer falls back to its own value or the default). `base_generations`
is required by the request shape but not consulted. The caller is admitted as
for any `config.plan`. A `set` value must be valid on its own for the marked
setting, merged over the setting's defaults. The reply keeps
`op: "config.plan"` but carries no plan view:

```json
{"op":"config.plan","record":{"kind":"fleet-setting/v1","id":"…","fleet_id":"…","issuer":"subc","subject":{"guard":"<module>","key":"/limit"},"value_digest":"…","supersedes":null,"generation":1,"issued_at_ms":0},"record_b64url":"…","payload_b64url":"…","subject_key":"…"}
```

`record` is the complete unsigned `fleet-setting/v1` record; `record_b64url` is
its canonical (RFC 8785) bytes. `payload_b64url` is the detached value,
canonical `{"set": <value>}` or `{"clear": true}`, and `value_digest` is its
SHA-256. `id` is 128 random bits. The `issuer` is `subc`, the guard that enforces settings.
`supersedes` and `generation` chain to the newest record this computer knows for
the subject: the held record, a newer pending record (see `config.fleet_status`),
or the record of a dropped row (generation 1 when there is none). `subject_key` names the fleet
bucket entry `setting.<subject_key>`. The person's device signs the record and
the app publishes it; planning changes nothing here. Refusals:
`invalid_params` (not exactly one fleet edit, or a workspace or project selector),
`unknown_module`, `layer_forbidden` (the pointer is not a marked setting),
`value_invalid` (the value isn't valid for the setting, or the payload would be
over 64 KiB), `fleet_unavailable` (no fleet records have been delivered yet,
so the fleet id is unknown) and `config_unavailable` (no machine id, or the
module's settings can't be read).

**Delivery.** The reserved fleet key registry module delivers signed records
with `config.fleet_deliver` (section 5). Applying or removing a fleet value on a
stamped install commits one generation per changed module and delivery with
approval channel `fleet_record`; its approval id is the id of each changed
record, joined with commas in subject-key order (or `fleet:<id>` when a new
fleet's delivery drops an earlier fleet's values). A value that is removed,
for example by a clear, also commits a generation for its module. The generation carries the approved files of the last approved
generation unchanged, never pending file edits, and the module receives
`config.changed` as for any approved change. The rows and every generation of
one delivery are published together: if any module's views can't take its new
fleet values, nothing is published and the call answers `config_unavailable`.
Fleet rows, the fleet generations the store keeps and the summaries of pruned
fleet generations may take at most 24 MiB of the store between them; the oldest
summaries go first, then the oldest fleet generations the store doesn't need,
and a delivery that still doesn't fit is refused the same way, so this
computer's own settings history keeps the rest. Fleet values copied into the
person's own later generations aren't counted: they can't be dropped without
dropping the person's history, and each is at most the module's fleet
document. Fleet generations have a recent-history allowance of their own
(20 per settings tuple), so fleet changes never push the person's own
generations out of rollback history. A module whose applying fleet values don't
change gets no generation, so a record that waits for a module never holds up
the others. A module whose approved schema this daemon can't parse (for
example one an earlier release approved with a mark this release refuses) gets
no new fleet values, but a removal, such as a fleet switch, still takes the old
values out of its views: they are merged again with no fleet layer, under the
approved schema with its `x-ck-fleet` marks taken out, which gives the views a
healthy schema would. If even that fails, its views keep the old values, the
delivery still goes ahead for every other module, and `config.fleet_status`
says so (`schema_damaged`, below). A
store holding fleet rows records a minimum daemon version of 0.66.0, the first
release with the one-unit merge. On an
unstamped install the values apply to live views at once, and the module is
told to fetch its view again. Edits to this computer's own settings never
change which fleet record is held; they change only what the merge uses and
what `config.fleet_status` reports.

**Plan binding.** A `config.plan` whose user, workspace or project edits touch a
marked setting (the
setting itself, something inside it, or an object that holds it) records the
fleet record this computer holds for that setting in the apply plan, which the
plan's digest covers, at `plan.changeset.apply_plan.fleet_records`:

```json
[{"module_id":"a","pointer":"/limit","fleet_id":"…","record_id":"…","generation":1,"record_digest":"…","applies":true}]
```

`fleet_id` is the fleet whose records this computer held (`null` when it held
none); `record_id`, `generation` and `record_digest` (the SHA-256, in hex, of
the record's container as delivered, which tells apart two records with the
same generation and id) are `null` when no record is held. Approving or
applying the plan refuses `plan_stale` when any of these changed (a newer
record, a clear, a refusal, or a different fleet), so an app that copied
the shared value into the user settings plans again rather than putting an old
shared value back. The list also tells the app which shared version it copied.
A project settings write runs after the check, on the registry-root I/O
workers; until it ends (however it ends, even after its caller stopped
waiting), a fleet delivery or check leaves the bound subjects exactly as they
are, so the write lands against the records it was checked against. The
bound subjects still count toward the row limits below, and are never dropped
to make room. When the write ends, the daemon checks the bound modules again
on its own, so a record a check couldn't take meanwhile isn't left waiting
for the next delivery. Records delivered for a bound subject while it is
frozen are not kept (they are answered `waiting`, `guard_unavailable`), so the
registry must deliver them again after the write ends. Overlapping writes on
the same setting keep it frozen until the last one ends; the delivery still
verifies the subject's held records and keeps the verdict on them.

**Reads.** `config.show` lists the `fleet` layer document in `layers`, between
`default` and `user`, and maps pointers whose effective value comes from it to
`fleet` in `sources`. `through: "user"` includes the fleet layer. To preview
resetting a marked setting to its inherited value, use `through: "fleet"`:
the fleet value is merged over the setting's defaults without mixing in any
local values. If the setting has no fleet value, the preview shows its default
with source `default`.
`config.fleet_status {module_id?}` is admitted like `config.show` and replies:

```json
{"op":"config.fleet_status","subjects":[{"module_id":"a","pointer":"/limit","subject_key":"…","record_id":"…","record_digest":"…","generation":1,"state":"applied","overridden":[],"pending":{"record_id":"…","record_digest":"…","generation":2,"state":"refused","reason":"value_invalid"}}]}
```

Each subject names the marked setting by `pointer` (a map or object marked as
one unit is named by its own pointer), the record this computer holds, its
generation and state (`applied`, `applied_overridden`, `waiting`, `refused`),
the `reason` when there is one, and `overridden`: the pointers inside the
subject that this computer's user settings set. The state follows those
settings as they are now: a local value saved before the first record arrived
reports `applied_overridden` as soon as it does, and removing the last local
value inside the setting reports `applied` again without a new record.
`applied_overridden` reflects only the user layer: a workspace or project edit
inside the setting takes the setting in that project without being reported
here. `pending`, when present, is a newer record this computer keeps but
couldn't take yet: its value was refused here (`refused`, with the reason), or
its module isn't installed or can't be read while the held value applies
(`waiting`, `guard_unavailable`). It is checked again whenever the subject is
settled (a delivery, a declare, an approval of the module's declaration), and
replaces the held record once it passes; a record that waits because its
signer can't be checked here shows `waiting` with `signer_unknown`.

Each held or pending record carries `record_digest`: the fleet-records digest,
lowercase SHA-256 hex of the record's canonical JSON bytes (RFC 8785). Those
are the base64url-decoded `record_b64url` bytes from a fleet plan, not the signed
container. Use the digest to match the exact record in the hub's record store
even when records share an id and generation. Older daemons omit it, as do
synthesized rows with no held record.
The subjects of a module whose approved schema can't be parsed carry the reason
`schema_damaged`. When such a module's views still hold fleet values that no
held record gives (an earlier fleet's, which couldn't be taken out), each is
listed with its pointer, state `applied`, reason `schema_damaged`, an empty
`record_id` and `subject_key`, and generation 0: those values still apply
there, but they aren't this fleet's.
The list covers every subject this computer holds, including those of modules
that aren't installed or haven't declared their settings here (state
`waiting`, reason `guard_unavailable`); `module_id` narrows it to one module,
installed or not.

**After a new approval key.** A value stays in force on a computer after the
device that signed its record was removed. A computer that is added later
refuses that record (`signer_removed`), so the shared value would be missing
there without a word. When a person's device gets a new approval key, the app
therefore signs the same values once more. `config.fleet_renew` prepares these
records:

```json
{"op":"config.fleet_renew","signer":"<fingerprint of the old key>","after":"<subject_key>"}
```

```json
{"op":"config.fleet_renew","renewals":[{"module_id":"a","pointer":"/limit","record":{"kind":"fleet-setting/v1","id":"…"},"record_b64url":"…","payload_b64url":"…","subject_key":"…"}],"next":"<subject_key>"}
```

It is admitted like `config.fleet_status` and changes nothing here. `signer` is
the fingerprint as in the key book: 64 lowercase hex digits. A subject is
listed when all of this holds:

- the record this computer holds for it was signed by that key, however long
  ago the key was removed;
- the record sets a value (`{"set": …}`), so a clear isn't renewed;
- the value applies here (state `applied` or `applied_overridden`);
- no newer record is pending for it. The value that applies here isn't the
  person's newest one then.

`record`, `record_b64url`, `payload_b64url` and `subject_key` are as in the
reply to a fleet edit: an unsigned record with a new id, chained to the newest
record this computer knows for the subject. The payload has the bytes of the
held one, so the value can't change on the way. The app shows the person the
settings with their values and signs only what the person confirms: a lost
device may have signed something that the person never wanted.

The `id` of a renewal starts with eight zero digits, and its other 96 bits are
random. Of two records with the same generation the one with the higher `id`
counts, so that a newer edit made at the same time wins over a renewal. A reader
must not treat such an `id` as special.

Renewals come in the order of `subject_key`. A reply holds at most 64 of them
and at most 2 MiB. `next` is there when more follow; send it as `after`. Each
call makes new record ids, so sign what one round of calls returned. Refusals:
`invalid_params` (`signer` isn't 64 lowercase hex digits, or `after` isn't 32),
`fleet_unavailable` (no fleet records have been delivered yet) and
`config_unavailable`. A daemon before 0.73.3 answers `unknown_control_op`.

The state is the one that `config.fleet_status` shows, so a value that applied
stays listed when its module was removed later or isn't connected. A record that
arrived while its module was missing here (`waiting`) isn't listed. A computer
that has the module lists it.

### `app.open` and `connection.describe`

`{"op":"app.open","app":"<id>"}` replies with
`{"op":"app.open","status":"launched","pid":4242}` or
`{"op":"app.open","status":"already_running","pid":4242}`.
The refusal checks are, in order: `app_open_not_used` (macOS or no launcher),
`app_open_disabled` (release launch off and no applicable test approval),
`app_unknown`, `app_updating` (a new version is being put in place; the same call
works a moment later), `app_not_installed`, and `app_verification_failed`. The
already-running success check comes between the unknown-app and updating checks.

On Windows and Linux, the running copy can send
`{"op":"app.open","app":"<id>","after_exit":true}` before it exits. At the
already-running check, the daemon checks that the connection belongs to the
copy it launched and that the launch is still live. It immediately replies
`{"op":"app.open","status":"after_exit","pid":4242}`, naming the old copy.
Only one wait runs per app; repeats from the running copy get the same reply.
The wait survives the connection but not the service. If the copy exits within
20 seconds, the daemon tries an ordinary open: it places any waiting version,
checks the resulting installation, asks the person for approval if it is a
trusted test build, and starts nothing if a copy is already running. A timeout
starts nothing. The daemon logs how the background open ended.

Leave `after_exit` out when false. It changes no other answer: a different
caller still gets `already_running`, an app that is not running opens as usual,
and refusals stay refusals (including `app_open_not_used` on platforms without a
launcher). Older services ignore the member.

On Linux two refusals follow. `app_no_desktop`: this account has no desktop open on
the computer, and nothing was started. At each start the service asks the person's
systemd manager for the variables that lead to the screen, because its own can be
older than the desktop. They count only when the display server behind them runs
under this account, or as root for a session of this account. `app_ended_at_start`:
the app ended with an error within a second after its start. When a package is
missing (exit code 78 from Alfonso 0.2.1 on), the message says so and names the
command that tells which one.

The Rust client's `SubcConsumer::app_open` and `SubcConsumer::app_open_after_exit`
return `AppOpenReply` or `AppOpenError::Refused { code, message }` for any daemon
error frame; other failures are `AppOpenError::Call`. Use
`AppOpenReply::opens_after_exit()` to recognize the deferred reply. Future status
strings and refusal codes are preserved. Handler-produced examples and the
regeneration command are in [`app-open-v1`](../vectors/app-open-v1/README.md).
Test: `app_open_vectors_match_real_handler_bytes` (`crates/subc-daemon/src/app_open/tests.rs`).

`{"op":"connection.describe"}` replies with
`{"op":"connection.describe","local":false}` for loopback TCP, or
`{"op":"connection.describe","local":true}` for the daemon's local listener
(Unix socket or Windows named pipe). When recognised, the reply also includes
`"operator_app":{"app":"<id>","pid":4242}`. That value is computed by the
same function as `route.bind`'s operator-app delivery decision; bind delivery
additionally requires the target's `operator-app/v1` capability. The field is
omitted when no app would be stamped. If the check did not finish, the reply
includes `"check_incomplete":true`; ask again after a short pause. If neither
`operator_app` nor `check_incomplete` is present, the daemon looked and
recognised nothing. See the [incomplete-check reply sample](../vectors/app-trust-v1/connection-describe-check-incomplete.json).
A released Alfonso is recognised from version 0.2.1 on, on macOS, Windows and
Linux. The three systems share this one version floor (`RELEASE_FLOOR` in
`cortexkit-release-index`). Pre-releases of 0.2.0 and an app without a readable
version stay unrecognised. A development build can be stamped after explicit
approval. Windows and Linux also need the app to be opened by the daemon, and
Linux has further identity checks (see below).
Test: `operator_app_production_recognises_released_apps_from_the_first_public_version` (`crates/subc-daemon/tests/operator_app_defaults.rs`).

When the daemon supports both [review operations](#desktop-review-watch-and-answer)
and the connection has a current `alfonso-desktop` mark, the reply includes
`"operator_review":{"watch":true,"answer":true}`. Otherwise the field is omitted.

When an unstamped macOS connection identifies a development build with signing
identifier `dev.cortexkit.alfonso`, it can also report one of these diagnostics:

- `"dev_build":{"status":"untrusted","cdhash":"<40 lowercase hex characters>"}`
  means the app meets the build rules but has not received a stamp.
- `"dev_build":{"status":"ineligible","reason":"<plain sentence>"}`
  means the app breaks a signing, runtime, or bundle rule.
- `"dev_build":{"status":"unavailable","reason":"<plain sentence>"}`
  means the daemon could not read its trusted-build keychain item. Later calls
  retry the check without prompting.

The field is absent for other connections and for stamped builds. It is not
proof of operator identity and never appears on `route.bind`. Recognition
never prompts; reconnect after trusting a build. A Rust client does that with
`SubcConsumer::reconnect`, keeping the consumer its feeds share.

These are facts at the call, not a lifetime promise. Revalidation can withdraw
recognition, and a reconnect establishes a different connection. No request
field can select another connection. `SubcConsumer::describe_connection`
returns `Some(ConnectionFacts)` on a supporting daemon; only the client
dispatcher's `unknown_control_op` refusal returns `None` for an older daemon.
An absent result means the daemon doesn't support this query; it says nothing about whether the connection was recognised. All other failures remain errors.
Tests: `connection_describe_wire_shapes` (`crates/subc-control/src/connection_describe.rs`),
`operator_app_bind_is_gated_independently_and_the_stamp_survives_route_commit` (`crates/subc-daemon/src/peer_manifest_tests.rs`),
`describe_connection_decodes_facts_and_only_unknown_control_op_is_older` (`crates/subc-client-rs/src/consumer/connection_ops_tests.rs`), and
`describe_connection_reports_tcp_and_local_listener_on_real_daemon` (`crates/subc-client-rs/tests/real_daemon.rs`).

#### Shared kept release index

Setup and upgrade keep one [signed release index](data-model.md#kept-release-index)
for module origin and desktop app verification. A release match can come
from an older verified generation if `current` still lists the component
and admits the matched version: at or above its `min_version` if set, and
no newer than the version listed in `current`. A bad `current` signature
does not fall back to history. `app.open` also applies its own platform
policy and version floor; sharing the index does not grant an `operator_app`
stamp.

The module mark `first_party: true` means that the
daemon verified the running image of a ready, supervised spawn as an admitted
release or, on a development daemon, as a verified development placement. The
[first-party launch eligibility rules](operating-the-daemon.md#first-party-mark)
apply, and the spawn's own HELLO must say `hosts_third_party_code: false`. On activation the
spawn's own HELLO-requested declarations become its approved set. On a stamped
store that is so for a release only; there, a person approves the declarations
of a development build. A lowered
spawn shows `origin: other` and `first_party: false`, with no approved
declarations.

#### Windows and Linux operator apps

Only a daemon-launched `alfonso-desktop` can receive a stamp. An app that the
person starts from its file stays unrecognised, also when it is the installed
release. `app.open` prefers the installed release if its held bytes
match `executable_sha256` for this platform in the kept signed release index,
and the indexed version meets the release floor. Otherwise it tries trusted
test builds, newest first, until a recorded path still matches its digest.
Explicit test approval does not depend on the release floor.
`app.open` never takes a path, process arguments or environment variables.

**Show a Catalog package in Alfonso.**

`server.describe.capabilities` includes `app-open-show/v1` on supporting
daemons. A caller of `app.open` can add a page to display:

```json
{"op":"app.open","app":"alfonso-desktop","show":{"kind":"catalog_package","name":"@scope/name"}}
```

The name is at most 200 bytes and matches
`@[a-z0-9]([a-z0-9-]*[a-z0-9])?/[a-z0-9]([a-z0-9-]*[a-z0-9])?` exactly.
The daemon refuses without opening the app for an unsupported kind
(`app_show_unknown_kind`), invalid name (`app_show_invalid_name`), a different
app (`app_show_wrong_app`), or `after_exit: true` (`app_show_after_exit`). A
malformed body gets `invalid_control_body`. The normal launch checks still
apply. A page request grants no authority to install, update or remove anything.

A successful reply to a request with `show` also includes `"show":"given"`
(the watch's writer accepted the item, not an acknowledgement from the app)
or `"show":"waits"`. The service retains only the newest waiting page, for up
to 60 suspend-inclusive seconds. It gives the page only once, to the newest
eligible watch. No behavior or body bytes change for requests without `show`.

`HELLO_ACK.subc_ops` and the client operation list include `app.show_watch`.
Alfonso sends `{"op":"app.show_watch"}` as a channel-0 `REQUEST` with
`FLAG_SUBSCRIPTION`. The daemon sends `PUSH` on the request correlation:

```json
{"event":"ready"}
{"event":"show","show":{"kind":"catalog_package","name":"@scope/name"}}
```

The first item is always `ready`. A connection without the current trusted
Alfonso mark gets `operator_carrier_required`; a second watch on that same
connection gets `already_watching`. `CANCEL`, connection close or loss of the
mark ends the watch. Reconnect and open a new watch to receive new pages.

See [app-show-v1](../vectors/app-show-v1/README.md) for wire samples.

**Launch checks.**

Starting an app grants nothing to the caller. A signed release never asks for
approval when it opens. A test build needs the launch approval described below.

When a new version of the installed app waits, `app.open` first runs the
installed `ck app place-waiting --json`, for at most 60 seconds. If another `ck`
is placing that version right now, or there is no answer in that time, the call
is refused with `app_updating`. The placement itself goes on. After every other
answer the installed app is opened, whether it is the new or the old version.

Windows checks the executable from a handle that denies writes and deletion.
The daemon creates the process suspended outside its job object, compares its
image with the held file, and only then resumes it. Local named-pipe clients
are checked against the live process ID and start time. The installed release is
`%LOCALAPPDATA%\Programs\Alfonso\Alfonso.exe`, where setup puts it. Test builds
need neither that path nor the kept index pair.

#### Linux operator app

`ck setup alfonso-desktop` is opt-in; a first install started by the small
downloaded Alfonso includes it. On Linux it installs the per-user app
and a desktop entry that runs the app's own `alfonso-launcher`, or
`ck app open alfonso-desktop` for an older app without one.
`ck upgrade` downloads a new version and keeps it until the app is closed; see
the [setup contract](setup-and-upgrade-contract.md). The install path is
`<install home>/apps/alfonso-desktop/alfonso-desktop`. Setup and `ck app place-waiting` place
the required `alfonso-desktop-page-view` and `alfonso-desktop-bus` (the app's
way to the desktop's file and folder dialogs) and, when included in the release
archive, `alfonso-desktop-pdf` and `alfonso-launcher` alongside the app. Trust comes from the
signature and the executable digest, not the paths or their ownership. After a
module-only upgrade the installed app can still match an older generation in
the shared kept index, subject to the same current admission and app policy.
The index supplies an `executable_sha256` for a zip only when the zip contains
the named executable exactly once. For Alfonso that name is `Alfonso.exe` on
Windows, `alfonso-desktop` on Linux and
`Alfonso.app/Contents/MacOS/alfonso-desktop` on macOS. A release of the app
without that checksum on any system is not listed, and setup refuses such an
entry before it changes anything. This does not cover system packages,
AppImage, Flatpak or Snap.

The daemon hashes a sealed in-memory copy of the selected executable and runs
only that copy. There is no fallback to executing the installed or approved
path directly. The app receives only allowlisted session
variables from the daemon. A systemd user scope, when available, provides
containment but does not affect the stamp; otherwise the daemon launches the
same verified image directly.

The first failed launch check refuses `app.open` with `app_verification_failed`;
the message starts with `<reason>: `. A missing install still answers
`app_not_installed`.

| Launch check failure (in order) | Reason |
| --- | --- |
| No kept index and signature pair. | `index_missing` |
| The signature fails, or the kept pair is unreadable or malformed. | `index_signature_invalid` |
| The component or its asset for this target is absent. | `asset_missing` |
| The asset has no `executable_sha256`. | `digest_missing` |
| The version does not meet the Linux release floor or the current index's version policy. | `below_floor` |
| The install is not a regular file, or cannot be opened or read. | `install_unreadable` |
| The sealed copy's hash differs from the signed digest. | `digest_mismatch` |
| The in-memory file cannot be created, sealed or executed, or the launch handoff fails. Before Linux 6.5, the handoff also fails when the local socket's accept loop does not answer within 3 seconds, because the app could then not be recognised. | `memfd_exec_denied` |

A local socket peer is a candidate only if its socket peer PID matches a
pending or live app launch entry. Every use of the mark checks the same
conditions afresh, not only `connection.describe` and eligible `route.bind`
calls: `app.confirm` before its question and again after the answer, a review
answer, a settings approval, an operator shortcut, and the name in a question.
Each check waits briefly for a pending launch to finish so an app that connects
immediately can be recognised.

| Stamp condition (in order) | Reason when it fails |
| --- | --- |
| The launch entry is live after waiting for any pending exec. | `launch_pending` |
| The kernel's `SO_PEERPIDFD` for this connection identifies a live process with the entry's PID. On a kernel without that option (before Linux 6.5), [the connection's credentials](module-surface.md#recognising-the-app-before-linux-65) name the launched process instead. | `peer_identity_unverified` |
| `/proc/sys/kernel/yama/ptrace_scope` is readable and at least 1. | `ptrace_unrestricted` |
| The peer is non-root and `/proc/<pid>/status` is owned by uid 0 because the app made itself non-dumpable. | `dumpable` if the non-root peer owns the file; `dumpable_unknown` if stat fails, the process has vanished, the peer is root, or another uid owns it. |
| `/proc/<pid>/status` reports `TracerPid: 0`. | `traced` if another process traces the app or the field cannot be read. |
| The launch entry is still live and its pidfd still refers to a live process; a test build still has its approval. | `launch_exited`, or `not_trusted` after revocation. |

If `/proc` is mounted with `hidepid` and hides the app's status file from the daemon, the app stays unstamped (`dumpable_unknown`).

An unstamped candidate's own `connection.describe` reply includes
`"linux_app":{"status":"unstamped","reason":"<reason>"}` with the first failed
stamp condition. The field is absent for stamped connections and non-candidates,
and never appears in `route.bind`. See the handler-produced
[`linux-app-v1` examples](../vectors/linux-app-v1/README.md).

Replacing the kept index does not invalidate a live **desktop app** launch;
the next launch verifies again. If the kept pair is missing or its signature
fails, run `ck setup alfonso-desktop` to repair it when the index still
advertises the installed version. If the installed app matches no admitted
digest, run `ck upgrade`. The Linux host line in
`ck doctor` checks the local installation and kernel. The daemon launch check
is separate and cannot diagnose another connection. A desktop-menu launch
does not show `ck app open`'s error
output. For the stamp's guarantees, kernel requirements and restart behaviour,
see [Linux operator-app trust and limits](module-surface.md#linux-operator-app-trust-and-limits).

### `app.trust`, `app.trusted`, and `app.untrust`

These channel-0 operations require an owner-local connection (Unix socket or
Windows named pipe). They are advertised in `subc_ops` on macOS, Windows and
Linux. Use `ck app trust <path>`, `ck app list` (alias `ck app trusted`), and
`ck app untrust <selector>`; add `--json` for the raw reply.

#### macOS code signatures

The path names an `.app`, and `ck app untrust` takes a full cdhash on macOS.

| Request | Response |
| --- | --- |
| `{"op":"app.trust","path":"/absolute/path/Alfonso.app"}` | `{"op":"app.trust","entry":{...}}` |
| `{"op":"app.trust","path":"/absolute/path/Alfonso.app","expected_cdhash":"<40 hex>"}` | Trusts only the build with that code hash. |
| `{"op":"app.trusted"}` | `{"op":"app.trusted","entries":[...]}` |
| `{"op":"app.untrust","cdhash":"<40 hex characters>"}` | `{"op":"app.untrust","removed":true}` (false if absent) |

Each entry has `identifier` (`dev.cortexkit.alfonso`), `cdhash` (40 lowercase
hex characters), `version`, `build_time` (string or null), and `added_ms`
(Unix epoch milliseconds, for display only: whether a connection came after the
approval doesn't depend on the computer's clock). The version comes from the signed
`CFBundleShortVersionString`. Set `CortexKitBuildTime` in the signed
`Info.plist` to a UTC ISO 8601 string, e.g. `2026-11-29T12:00:00Z`; an absent
or invalid value is shown as `unknown` and stored as null.

Trust validates the app's ad-hoc or real signature, hardened runtime, and
sealed bundle. It refuses `get-task-allow`, `disable-library-validation`, and
`allow-dyld-environment-variables` entitlements even when set to false. Nested
code must match the cdhash in its parent's seal. Use single-architecture nested
executables and frameworks with one version so the seal can pin all of them.

On macOS, `expected_cdhash` is the full code hash that `connection.describe`
reported for the untrusted build. It has exactly 40 hexadecimal characters.
Uppercase is accepted and converted to lowercase. Any other value is refused
`invalid_control_body`. After validating the bundle, the daemon compares this
member with the hash it computed. A difference is refused `build_changed`, with
`detail: {"cdhash":"<hash found>"}`. The daemon shows no prompt and stores
nothing. This check comes before the already-trusted shortcut, so a different
build at the path cannot succeed merely because that build is already trusted.
The same in-memory entry then goes to the prompt and the trust store. The bundle
is not read again. The successful reply's `entry.cdhash` is the hash that was
trusted.

Without `expected_cdhash`, the request bytes and behavior are unchanged.
`ck app trust` does not send the member. Older macOS daemons ignore this unknown
member and approve the build at the path without comparing its hash. Send it
only when `HELLO_ACK.subc_capabilities` contains
`app-trust-expected-cdhash/v1`. That capability is advertised on macOS only.

A Rust app asks for this with two calls:

1. `SubcConsumer::app_trust_connection` sends `connection.describe` and
   `server.describe` over one connection. A client connection gets no HELLO_ACK;
   `server.describe` returns the same lists as `subc_ops` and `capabilities`.
   The returned `AppTrustConnection` has the facts with the code hash to show,
   and `offers_app_trust()` says whether both the operation and the capability
   are there.
2. `SubcConsumer::app_trust` takes that value and the path. It sends the hash
   from that description over that same connection, at most once.

If that connection is gone, nothing is sent (`CallError::NotSent`), and the
call makes no new connection. If the connection ends after the send, the
outcome is unknown (`CallError::OutcomeUnknown`): reconnect and ask
`connection.describe`. Without the capability the call returns
`AppTrustError::Unsupported` and sends no `app.trust`. It waits up to 300
seconds, 10 more than the service waits for the person, and dropping the future
withdraws the question.
Tests: `crates/subc-client-rs/src/consumer/app_trust_tests.rs`.

Only a new eligible build asks you to verify it's you. Approval pins the cdhash, not
the path. The build at `path` need not be the caller: the CLI can request
trust too. An untrusted copy of Alfonso can ask for trust over its owner-local
connection; its `connection.describe` reports `dev_build.status: "untrusted"`
both before approval and on that same connection afterwards. The Verify it's
you prompt names the app bundle path, requesting program and executable path,
version and build time. With [`question_details`](operating-the-daemon.md#safety-levels-and-live-daemon-settings),
it also shows the first 16 hex digits of the code hash. It says "Only
approve a build you just built or installed." An approval does not upgrade
already-open connections. Reconnect to receive the stamp. Any owner-local
program can untrust a build without a prompt: removal can deny access, never
grant it. The daemon closes all open connections stamped for the removed
cdhash, ending their routes. When the build reconnects,
`connection.describe` reports it as untrusted.

The daemon stores up to 64 builds in its own data-protection keychain access
group. One entitled daemon per user writes the list. An unsigned daemon, or
one without access to that group, cannot grant
or recognize trusted dev builds. There is no file fallback.

#### Windows and Linux executable checksums

On Windows choose `Alfonso.exe`, not the launcher. On Linux choose the app
executable. The daemon opens the file and hashes the held bytes. The Verify
it's you prompt (Windows Hello or polkit) names the path, requesting program,
size, and version and build time when available. With `question_details`, it also
shows the first 16 hex characters of the SHA-256. It ends with `Only approve a build you just built or installed`.
The size and digest come from the held bytes. The version and build time are
what the file reports about itself, read from its path, so they describe the
build without proving it.
A changed file requires a new approval. New approvals do not
mark a process that was started directly: reopen with `ck app open alfonso-desktop`.

On Windows and Linux, `app.trust` ignores `expected_cdhash`, as the checksum
request form ignores other members it does not use. No hash comparison is added
on those platforms.

On the first open of each trusted path and checksum after the daemon starts,
the daemon verifies the launched image and asks you to verify it's you through Windows Hello or
polkit before recognising the process as Alfonso Desktop. The prompt names the
program path and, with `question_details`, shows the first 12 hex characters of its SHA-256. Approval
lasts until the daemon restarts or the record is removed or changed. Opens of
the same build share any prompt in progress. If approval is refused, times
out, or is unavailable, the app still runs but is not recognised as Alfonso
Desktop. The next open asks again without restarting a running app. A
connection that was already accepted without recognition must reconnect.
After three declines from the same caller within ten minutes, opens from that
caller do not prompt for ten minutes. `app.open` reports the cooldown, and a
running test build remains unrecognised.

The same `app.trust` and `app.trusted` operations return checksum entries
`{"sha256":"<64 hex>","path":"<absolute path>","version":"<optional>","trusted_at":123}`.
`trusted_at` is Unix epoch milliseconds. Untrust uses
`{"op":"app.untrust","selector":"<digest prefix or absolute path>"}` and
returns the same `removed` reply as macOS. Ambiguous digest prefixes are
refused. On Windows a path selector matches another spelling of the same
file (case, or a different path to it that resolves the same way). Removal
withdraws the approval at once, closes every daemon connection of a running
launch it approved (reason `app_untrusted`, which ends the routes bound on
them), and waits for an image handoff already in progress, not for a pending
Verify it's you prompt. Removal cancels any pending approval. It does not stop the
app. If the shorter list
cannot be saved, the reply is `app_trust_store_unavailable`, but the
withdrawal stands until the daemon restarts.

The daemon reads, copies and hashes at most 1 GiB of an executable; a larger
file is refused with `too_large`. On Windows a launch runs a private copy of
the executable, and a failure to make it is reported as `launch_copy_failed`.

The daemon stores up to 64 records in `<data>/app-trust/trusted-builds.json`.
On Windows `<data>` defaults to `%LOCALAPPDATA%\cortexkit`; on Linux it is
`$XDG_DATA_HOME/cortexkit` or `$HOME/.local/share/cortexkit`. These platforms
have no sealing key for the store of approved settings, so both stores use
digest-only integrity. A program that can rewrite the same user's daemon
data folder can insert a test approval without a prompt. It still cannot
change the bytes of a running app through the trust record or forge a release
signature.

The human-readable `ck doctor` requests
`{"op":"app.trusted","launch_check":true}` without starting the app. A supporting
daemon adds `launch_check: {"reason":"…","message":"…"}` to the list. Possible
reasons include `not_trusted`, `digest_changed`, `below_floor`,
`index_missing` and `too_large`. At most two launch checks run at once. An older daemon may omit the field. Readiness does not mean
that a connection has received a stamp.

See [`app-trust-v1`](../vectors/app-trust-v1/README.md) for byte-checked
samples of the `connection.describe` diagnostics, `app.trust` replies and
refusals, the `route.open` refusal for an untrusted build, and HELLO_ACK
operation lists.

Phone build attestation is a separate bind-only peer fact: a target declaring
`peer-build/v1` receives `peer_build: "production"` only for an opener attested
as `reserved:callosum` whose build claim was exactly `production`. No other
value is sent; absent claims, other values, other openers, and targets without
the capability omit the key, never send `null`. The raw `build_class` key never
appears in a bind, and targets without the capability keep their existing bind
bytes. HELLO_ACK `subc_capabilities` advertises `peer-build/v1`. See
[route-bind peer facts](module-surface.md#4-routes-routebind).

### `app.confirm`

After the three-second hold on **Delete account**, Alfonso Desktop sends this
channel-0 request if HELLO_ACK advertises `app.confirm`:

```json
{"op":"app.confirm","action":"delete_account"}
```

Before each signature approving a request from another computer, Alfonso
Desktop asks for local presence with:

```json
{"op":"app.confirm","action":"approve_for_computer","computer":"Büro PC","summary":"Add a shared workspace"}
```

`computer` must be 1–64 Unicode scalar values, and `summary` must be 1–200.
Both must be printable single-line text without control characters or bidi
formatting characters. Leading or trailing whitespace is refused, not trimmed.

Before signing a fleet grant or setting, Alfonso Desktop uses `approve_grant`:

```json
{"op":"app.confirm","action":"approve_grant","targets":"this_computer","summary":"Add a shared workspace"}
{"op":"app.confirm","action":"approve_grant","targets":"every_computer","summary":"Add a shared workspace"}
{"op":"app.confirm","action":"approve_grant","targets":["Büro PC","Laptop (ab12)","Studio PC"],"summary":"Add a shared workspace"}
{"op":"app.confirm","action":"approve_grant","targets":{"count":7},"summary":"Add a shared workspace"}
```

Use the name list for one to six named computers, with the same display text
rules as `computer` above. A name can include a short ID to disambiguate it.
Use the count object for a fixed list of seven to 64 computers whose names
are shown in the app. It does not mean every computer. The same `summary`
rules apply as for `approve_for_computer`.

An `approve_grant` request with more than six names or a count over 64 is
refused with `invalid_request` and `detail.reason: "too_many_targets"`. A name
over 64 Unicode scalars uses `"target_too_long"`; a summary over 200 uses
`"summary_too_long"`. Nothing is truncated. An empty list or string, a count
below seven, or otherwise malformed text or targets receives
`invalid_control_body`. Those refusals never show a prompt.

Before a write invoked through the computer's accessibility interface, Alfonso
Desktop can ask for a local check with `screen_reader`:

```json
{"op":"app.confirm","action":"screen_reader","summary":"Send a message to SUBC","reuse":true}
```

`summary` follows the same rules and refusal codes as `approve_grant`. `reuse`
is optional and defaults to `false`.

The daemon requires a current `operator_app` mark for `alfonso-desktop`. A
marked release or a marked development build approved with `ck app trust` can
call it. Check the mark with `connection.describe` on the same connection.
Removing trust revokes the mark; clients without the mark and module
connections receive `operator_carrier_required`. A missing or unknown action
or malformed action field receives `invalid_control_body`. Those refusals show
no prompt.

The daemon owns the prompt text. For `approve_for_computer`, it shows
`Approve a request from {computer}: {summary}`. For `approve_grant`, it shows
`Approve on this computer: {summary}`, `Approve on every computer: {summary}`,
`Approve on {A}, {B} and {C}: {summary}`, or
`Approve on the {count} computers listed in the app: {summary}`. For
`screen_reader`, it shows `{summary}` or, if reuse is requested and allowed,
`{summary}, and allow screen-reader actions in Alfonso for 15 minutes`.
Each prompt adds `Requested by: Alfonso` on the next line. It uses the same Verify
it's you check as `ck app trust`: Touch ID or the Mac password, Windows Hello,
or the polkit password dialog on Linux. It never uses a paired device.
Without a polkit agent, Linux returns `operator_presence_unavailable`. Neither
desktop trust nor a safety setting skips the prompt. Wait up to 290 seconds.
Closing the connection or cancelling the request withdraws a
pending prompt. The Rust SDK's `SubcConsumer::app_confirm` uses that deadline
and sends cancellation when its pending future is dropped.

```json
{"op":"app.confirm","outcome":"confirmed"}
```

Only a successful `screen_reader` reply includes `window_ms`:

```json
{"op":"app.confirm","outcome":"confirmed","window_ms":900000}
```

`window_ms` is `900000` only when `reuse` is `true` and
[`screen_reader_actions`](operating-the-daemon.md#safety-levels-and-live-daemon-settings)
is `one_check_per_window` both when the prompt is prepared and when the person
confirms. Otherwise it is `0`, so the check covers only this action. The app
keeps any reuse period in memory and ends it on lock, sleep, user switch,
quit, or disconnect. The daemon keeps no window. The Rust SDK exposes this
reply through `SubcConsumer::app_confirm_screen_reader`.

Only `confirmed` lets the app send the deletion request to the account server
or sign the approval, fleet grant, or fleet setting, or carry out the requested
screen-reader action. The daemon neither performs the action nor issues a token.
Except for `approve_review` (below), presence refusals include daemon-origin errors:
`operator_declined` with `detail.reason: "person"`, `"not_authenticated"` after a
wrong password on Linux, or
`"backoff"` and `detail.retry_after_ms` after three declines in ten minutes for
the same caller. Only `person` counts as a decline. Every operation that asks
the person shares this count, and each of its `backoff` refusals has
`detail.retry_after_ms`. A question of a module (`operator.confirm`) follows a
second rule instead: after each `person` answer, that module can't ask for the
same principal for 30 seconds. Both end in the same `backoff` refusal, and
nobody was asked. `operator_presence_unavailable` carries an open
`detail.reason`, for example `no_presence`, `provider_error`, `queue_full`,
`provider_stuck`, `unsupported_platform`,
[`account_without_password`](#account-without-password), or `timeout`. Treat errors and unknown
outcomes as not confirmed.

See [`app-confirm-v1`](../vectors/app-confirm-v1/README.md) for wire samples.

#### `approve_review`

After a fresh Approve press on a full review from another computer, a paired
Alfonso Desktop asks its own daemon for a presence check before signing. It
uses the same channel-0 `app.confirm` request and authority rules, and only
sends this action when `HELLO_ACK.subc_ops` lists `app.confirm.approve_review`:

```json
{"op":"app.confirm","action":"approve_review","computer":"Büro PC","check_code":"4F2-9AC"}
```

`computer` follows the `approve_for_computer` name rules above. `check_code`
must match `^[0-9A-F]{3}-[0-9A-F]{3}$`. An invalid field returns
`invalid_control_body` without showing a prompt. There is no `summary` field.
The prompt reads:

```text
Approve the review from {computer}. Check code {code}.
Requested by: Alfonso
```

The daemon tries to reserve the shared OS prompt slot immediately; it never
queues this action. The slot stays reserved until the provider returns, even if
the check is cancelled. Success is the usual `RESPONSE`
`{"op":"app.confirm","outcome":"confirmed"}`. Failures are ERROR frames with
code `operator_presence_unavailable` and `detail.reason`:

| `detail.reason` | Meaning |
| --- | --- |
| `busy` | Another prompt holds the slot. |
| `check_failed` | The OS check was cancelled, dismissed, or failed to verify. |
| `no_presence`, `provider_stuck`, `provider_error`, `unsupported_platform` | The local provider is unavailable. |
| `account_without_password` | The account has no password, so the check [can't succeed](#account-without-password). |

None of these is a decline or starts backoff. `approve_review` is for approvals
only; the presence check does not replace the press on the review screen.

### Desktop review watch and answer

`HELLO_ACK.subc_ops` advertises `operator.review_watch` and
`operator.review_answer`; `connection.describe` reports support on Desktop's
own connection. Every watch and answer requires a current `operator_app` mark
for `alfonso-desktop` on that connection. A frame received without the mark,
including after revocation, gets ERROR `operator_carrier_required`. The daemon
checks the mark again before accepting a successful OS check.

**Watch.** Send `{"op":"operator.review_watch"}` as a channel-0 `REQUEST` with
`FLAG_SUBSCRIPTION`. The daemon sends `PUSH` frames on the request correlation.
Only one watch per connection is allowed; a second gets ERROR
`already_watching`. `CANCEL` on the watch correlation or a connection close
ends the watch. Device-route reviews are never offered on a watch and cannot
be answered there.

Each watch starts with a snapshot, including after reconnect:

```json
{"event":"snapshot_begin","watch":7,"count":1}
{"event":"open","watch":7,"request_id":"<request ID>","review_digest":"<digest>","summary":"<title>","canonical":"<base64url>","expires_at_ms":1796688000000}
{"event":"snapshot_end","watch":7}
```

`watch` is the daemon's generation for this subscription. Desktop enables
answering only after `snapshot_end`. After the snapshot, `open` introduces a
review and `ended` closes it:

```json
{"event":"ended","watch":7,"request_id":"<request ID>","reason":"answered"}
```

If a review counted in `snapshot_begin` ends before its `open` is sent, the
daemon sends `ended` in its place, inside the snapshot. `count` counts both
kinds. Desktop ignores `ended` for a request it never saw open. The reasons
are `answered` (without saying how another surface answered), `expired`,
`withdrawn`, `unavailable`, and `withdrawn_here` (delivery ended on this
watch when its mark was revoked).

On revocation, the daemon ends the watch, sends `ended` with
`reason: "withdrawn_here"` for reviews it delivered there, invalidates the
connection's pending attempt and answers a press whose OS check was already up
with `not_open`. When revocation also closes the connection (explicit untrust
does so immediately), the close itself ends the watch and any pending answer;
`withdrawn_here` and `not_open` are best effort, and Desktop treats every
review shown on that connection as ended there.

**Answer.** After verifying and showing the full review with its check code,
Desktop sends a channel-0 `REQUEST` for a fresh press on that review:

```json
{"op":"operator.review_answer","watch":7,"request_id":"<request ID>","review_digest":"<digest>","decision":"approve"}
```

`decision` is `approve` or `decline`. The review must have been offered on this
connection's current watch generation. An explicit `decline` needs no OS
check. For `approve`, the daemon reserves the computer's one OS prompt slot
immediately or returns `busy`; nothing queues. The slot is shared with
summary-only `operator.confirm` and `app.confirm`. The one-use attempt is bound
to the connection, watch generation, request ID and digest. The prompt shows
only `Approve the review shown in Alfonso. Check code {code}.`

For a daemon-authored review only, an Approve press can replace that review's
own plain OS prompt. The daemon invalidates and withdraws the plain prompt,
waits for its provider to release the slot, then runs the fresh check described
above. It does not replace another request's prompt or accept the withdrawn
prompt's result. A paired device can still win during this handoff. If the check
fails or is cancelled, the plain prompt is not shown again; the review stays
open for a fresh Desktop press or a paired-device answer until expiry.

The daemon invalidates the attempt before withdrawing the prompt when the
review, watch or connection ends, the mark is revoked, or the answer is
cancelled. A late provider success cannot decide the review. The slot stays
reserved until the provider returns. Desktop never resends an answer after
disconnect; it opens a new watch and requires a fresh press if the review is
still open.

The answer's own correlation receives a `RESPONSE` with
`{"op":"operator.review_answer","outcome":"<outcome>"}`. These outcomes are not
ERROR frames:

| `outcome` | Meaning |
| --- | --- |
| `confirmed` | The current OS check verified and approved the review. |
| `declined` | An explicit Decline ended the review. |
| `check_failed` | The OS check was cancelled, dismissed or failed to verify. The review stays open; there is no decline or backoff. |
| `local_unavailable` | The local provider could not show an OS prompt. The review stays open. |
| `busy` | The slot was occupied. Nothing was queued; try again with a fresh press. |
| `not_open` | The review ended, was not offered on this watch, or the watch generation or attempt is no longer current. Nothing changed. |
| `digest_mismatch` | The review digest does not match. Nothing changed. |

### 2.1 `route.open`

```json
{
  "op": "route.open",
  "target": { "kind": "tool_provider", "module_id": "aft" },
  "expect_target": { "incarnation": "daemon-1", "spawn": 7 },
  "identity": { "project_root": "/path/to/project", "harness": "opencode", "session": "s-1" },
  "consumer_identity": { "module_id": "my-module", "launch_nonce": "..." },
  "consumer_capabilities": ["elicitation"],
  "role_versions": { "tool-provider": "v1" },
  "scope": { "owner": { "kind": "reserved", "module_id": "owner" }, "ref": "r-1", "scope_epoch": 3 }
}
```

- `target.kind` is `tool_provider`, `management_surface` or
  `internal_service` (with a `service_id`). A target that does not provide the
  matching role is refused `target_unavailable`; pipeline stages are never
  routable.
- `expect_target` is optional. Send it only if `server.describe` advertises
  `route-open-expect-target/v1`. Copy both `incarnation` and `spawn` from the
  target's `catalog.list` entry. A child carried across an in-place daemon
  upgrade keeps the incarnation of the daemon that launched it, both in the
  catalog and in the reply's `target`, so its pin stays valid across the
  upgrade. If the serving endpoint does not match the supplied pin, or has
  no supervised spawn (including prefix targets), the daemon
  sends no `route.bind` and returns `target_changed`. Its `detail` contains
  `expected` (the supplied pair) and `current` (the serving pair or `null` for
  a target with no spawn). After a blue/green cutover, the serving spawn is
  the candidate. A caller that wants to proceed must refresh the catalog and
  decide again using the new entry; do not retry by dropping the pin.
- `identity` is caller-supplied and unattested. The daemon canonicalises
  `project_root` and copies every field to the module, which may use them for
  scoping and attribution but never for authorization.
- `consumer_identity` is optional. When present, the daemon checks the nonce
  against the processes it spawned and refuses the open with
  `bad_consumer_identity` if it does not match (test
  `route_open_refuses_consumer_identity_that_fails_spawn_attestation` (`crates/subc-daemon/src/control/control_tests.rs`)). When absent, the opener is a direct
  key-holder.
- `consumer_capabilities` and `role_versions` are unverified declarations
  copied to the module. A malformed `role_versions` is refused as
  `invalid_request` with `detail.field: "role_versions"`.
- `admission_facts` is accepted only from the configured carrier module and
  only toward configured targets.
- `scope` opens the route under a scope; the rules are in
  [`scopes.md`](scopes.md) section 4.

Retry rules for the refusals are in [`wire-contract.md`](wire-contract.md)
section 5.1.

Availability refusals for a supervised target include `detail.state`, the
supervisor's module-state string (for example `starting`, `stopped`, `failed` or
`disabled`), and `detail.expected_back`, the daemon's own verdict that the target
is expected to serve again without operator action. For a lost process or
connection, a true verdict means the module is enabled and restarting, has a
respawn pending, or has restart budget left. It is not a promise that recovery
will succeed. A boolean `false` means the daemon does not expect to bring the
module back on its own: clients stop retrying `route.open` and return the refusal,
even for an otherwise retryable code. An absent verdict means unknown, including
when the supervisor's recovery state cannot be read.
`ck module stop` disables the module until `ck module start`, so callers get the
refusal at once rather than waiting through the stop.

A registered, supervised module that declares itself not ready keeps the
`module_warming` code. If the current process last answered `failing`, the
daemon sends `expected_back: false`. It uses the health `summary` as the
message if the summary passes the same plain-text and length checks as in
`supervisor.list`. Otherwise it uses the usual message. No health answer, an
`ok` answer or a `degraded` answer leaves `expected_back: true`, however long
the module takes to start. A ready module can still serve routes when it reports
`failing`.

A module stopped with `supervisor.stop_for_update` (`ck module stop <id>
--for-update`) is expected back while its update window is open: its refusals
keep their code and `detail.state` and carry `expected_back: true`,
`reason: "updating"` and `until_ms`, the window's end in Unix milliseconds, for
example `{"code": "target_unavailable", "detail": {"state": "disabled",
"expected_back": true, "reason": "updating", "until_ms": 1800000600000}}`.
Clients keep retrying as for any other `expected_back: true`.

The stop itself looks like the first half of a restart. `module.draining`,
`route.closing` and `route.closed` have the reason `restart`, `route.closed` has
`terminal: false`, and a module that declares `accepting-drain/v1` gets its long
limit to finish running work. Hosts that the module carries over a restart live
on. An older service used the reason `disable` with `terminal: true` here, gave
running work 30 seconds, and ended the hosts.

**`end_helpers: true`** is for a stop after which the module's stored data is replaced. A program that the
module carries over a restart (`carry_containment`) could otherwise go on writing into the old file, or
use a new one that it doesn't know. The daemon then:

1. tells the module `module.draining` with the reason `disable`, so that it closes its helpers' work properly. For
   clients nothing differs from an ordinary stop for an update: `restart`, `terminal: false`, `expected_back: true`. The
   drain keeps its limit, also the long one of `accepting-drain/v1`;
2. ends the module's container with everything in it, after the module has ended;
3. checks that nothing of it runs any more, and only then answers. `helpers: "ended"` means the module had a container for carried programs and it was proven empty, whether or not something was still in it. `helpers: "none"` means there was no such container.

If something of it still runs, or the daemon can't tell, the answer is the refusal `helpers_not_ended` with
`detail.remaining`, the number of processes as far as it's known. The module stays stopped, its update window stays open, and the caller
must leave the stored data alone. A stopped module is checked the same way, so a repeat is safe, and one after the
refusal can succeed. On macOS and on Linux without cgroup placement the check covers the
module's process group; a helper that left it is out of sight, as for the container itself (see [`daemon-config.md`](daemon-config.md)).

The daemon advertises `stop-ends-helpers/v1` in `server.describe`. An older one ignores the member, so check the capability first, and take only a reply with `helpers` as the proof.

Until the module has stopped, other operations on it wait, and so does a rescan that
changes or removes it. Operations on other modules go on.

Nothing but a request starts the module again. Once it is started the refusals
stop; if the window ends first, the module stays stopped and its refusals report
`expected_back: false` without `reason` or `until_ms`.
Samples are in `vectors/stop-for-update-v1`.

These details accompany supervised-but-unregistered `module_warming` and
`target_unavailable` replies, including waiting for a previous process, and the
registered-target checks for an inactive registration, a non-live supervisor
process, no forwarding connection, and `module_reloading`. A
`module_warming` refusal with `detail.reason: "declared_not_ready"` keeps that
reason and adds the recovery details for supervised targets. Targets that
registered without a supervisor entry omit both new fields.
For a supervised target, `declared_not_ready` always reports `expected_back: true`:
the registered process can become ready without restarting. A supervised-but-unregistered
`module_warming` also reports true, because the process is starting, running or
restarting and only has to register. A `module_reloading` refusal also reports
true, whether the daemon is draining the module or the supervisor is replacing its
process, because the planned restart, reload or
swap is already replacing the process and does not spend crash-restart budget.
An exhausted crash budget does not change these verdicts; if the replacement
fails, later opens can report `failed` and `expected_back: false`.
`required_capability_unprovided` keeps its reason and capability details without
`expected_back`: recovery depends on another module. `unknown_module`,
`module_removed` and `module_no_protocol` are unchanged.

A live registration that does not provide the requested role is refused with
`target_unavailable` and `detail: {"reason": "role_not_provided", "expected_back": false}`,
whether or not the target is supervised. Clients return the refusal without
retrying. A capability declaration does not substitute for a route role.
Availability checks run first: a process being replaced can register with
different roles, so the daemon returns its transient refusal instead.

On macOS, the daemon checks a local peer whose app bundle identifies itself as
Alfonso Desktop (`io.cortexkit.alfonso.desktop` or `dev.cortexkit.alfonso`)
before it opens a route to any module. That includes modules that never ask the
daemon whether a caller is the trusted desktop app (the `operator_app` stamp on
`route.bind`). Other callers are unaffected. Windows and Linux do not use this check
because they do not recognize desktop builds by local peer code identity.

| Refusal | Meaning |
| --- | --- |
| `operator_carrier_required` | This Alfonso Desktop build is not trusted. Do not retry on the same connection. For a development build, use `ck app trust <path to .app>` and reconnect once it is approved. A released app gets this when it is older than 0.2.1 or was changed after signing; it can't be trusted by hand, so install it again. |
| `operator_verification_unavailable` | The daemon could not finish checking the build, for example because the verifier is busy or the trusted-build store is unavailable. The opener can retry within its deadline. |

These refusals do not close the connection or disable channel-0 operations.
`connection.describe` still reports the `dev_build` diagnostic for an untrusted
development build.

## 3. Daemon pushes to clients

| Op | When | Fields |
| --- | --- | --- |
| `route.closing` | A module's routes are about to close. | `module_id`, `channels` (this connection's only), `reason`. |
| `route.closed` | The routes have closed. | As above, plus `drained` (whether in-flight work finished), `abandoned` (pending binds forced down), `excluded_subscriptions`, and `terminal` (whether the daemon will leave the module down until an operator acts). |

An absent `terminal` means unknown, as with older daemons. The Rust SDK preserves
the optional flag on route-end `OutcomeUnknown` and `NotSent` errors through
`CallError::terminal()`, alongside the unchanged `close_reason()`. The flag is
informational: restart and reload reasons still classify as `MayReopen`.

`reason` is one of `reload`, `restart`, `disable`, `crash`,
`capability_denied`, `scope_ended`, `scope_carrier_removed`,
`scope_delegation_changed`, `scope_parent_ended` (`RouteCloseReason` in
`crates/subc-protocol/src/lib.rs`). Tests:
`route_closed_after_unexpected_module_loss_reports_crash` (`crates/subc-core/tests/daemon_shutdown.rs`), and
`route_closed_crash_at_max_is_terminal` (`crates/subc-core/tests/forwarding.rs`).

## 4. Daemon requests and commands to modules

| Op | Kind | Purpose |
| --- | --- | --- |
| `route.bind` | Request | Bind a client route to a module channel. Carries `route_channel`, `epoch`, `target`, `identity`, the daemon-stamped `principal`, `consumer_capabilities`, `role_versions`, `admission_facts`, the scope stamp and the call mode. Success is an empty `route.bind` reply; a refusal is an `ERROR`, whose code and message reach the opener unchanged (test `route_open_module_rejection_uses_daemon_counter_key` (`crates/subc-daemon/src/control/control_tests.rs`)). |
| `health.check` | Request | Ask the module for its health. Reply: `status` (`ok`, `degraded`, `failing`), optional `detail`, `metrics`, `summary` (one plain sentence for people) and `causes` (facts for translated readers), as described in [module-surface.md](module-surface.md#5-health). Sent only to modules that declared the op in HELLO `control_ops`. |
| `config.review` | Request | Review a candidate settings tuple against its approved view. Return `refusals` for values the module can't accept; the daemon ignores the returned `fields`. |
| `presence.request` | Request | Check operator presence on the paired phone or paired desktop that opened the route (`presence-request/v1`), or, with `any_device: true`, on any eligible paired device (`presence-request-any/v1`). Sent only to the ready `callosum` registration with that catalog capability. |
| `projects.enumerate` | Request | Read Entorhinal's authoritative project/workspace registry for configuration planning and membership refresh. Requires the nonce-verified reserved `entorhinal` principal, readiness and HELLO `control_ops` opt-in. |
| `projects.generation` | Request | Optional. Ask the same registration whether the list of `projects.enumerate` has changed. Sent only when HELLO `control_ops` has it. |
| `module.draining` | Command | Tell the module it is draining, with `reason` and an absolute wall-clock `deadline_ms`. Treat the deadline as "no later than". `accepting: true` means admission is still open during the accepting phase; absent means admission closes now as before. |

What a module does with these is in [`module-surface.md`](module-surface.md).

`daemon_shutdown` is a module-only `module.draining` reason. A supervised
primary opts in through HELLO `module_capabilities` with
`drain-daemon-shutdown/v1`. It receives the reason during an announced daemon
shutdown or when the old daemon stops it before an in-place upgrade that will
not adopt it. The daemon never sends `daemon_shutdown` in client route pushes.

`drain-daemon-shutdown/v2` includes v1 and lets that primary take part in the
first phase of a daemon stop or restart. A `daemon_shutdown` notice that carries
`accepting: true` asks the primary to send `module.drain_ready` on channel 0 when
running tool calls have finished or been handed back. The daemon leaves other
modules serving until all participating primaries are ready or gone, or until
20 seconds elapse. An unmarked `daemon_shutdown` notice does not ask for
`module.drain_ready`.

`projects.generation` says whether that list has changed, without making it:
`{"op":"projects.generation","result":{"generation":<integer>,"incarnation":<string>}}`,
the same two values that the list has. The daemon asks for it only if the
registration declares it. The looks that the daemon repeats every second then
take the whole list again only when one of the values differs, and at least every
five minutes, because the list also has facts from the disk that neither value
covers. A plan, an approval and a delivery always read the whole list.

`projects.enumerate` uses the same channel-0 request/response framing as
`consent/v1`, not a routed capability request. The request is
`{"op":"projects.enumerate"}`. Success is
`{"op":"projects.enumerate","result":<EnumerateReply>}`, where `EnumerateReply`
is the `cortexkit-project-identity` 0.1.6 shape (projects with `rootRecords` and
workspaces with `root`, `fileId`, and optional `approval`). Refusals use an
`ERROR` frame containing
`{"code":"unavailable","message":"store not open yet"}`, for example, rather
than a successful response with an error field. The daemon maps refusals to
`project_registry_unavailable`, preserving the message. Queue admission and
reply share one 10-second deadline; a timeout refuses planning with the same
code. A stamped daemon persists the last successful membership snapshot. Capture
and edit plans, apply, and the delivery worker's periodic refresh update it.
Failed enumerations leave it unchanged. Stamped `config.get` uses that record
and the approved store without enumerating or opening a repository root. A
confirmed drop prevents further delivery, removes opted-in watch rows, and leaves
stored approvals intact for `config.show`.

`daemon.shutdown_intent` is a client-originated channel-0 request with
`{"intent":"restart"}`. It uses the same client admission as `supervisor.restart`
without asking you to verify it's you. Other or missing intents are refused with
`invalid_params`, except `end` on Windows (below). The reply contains `intent: "restart"` and a wall-clock
`expires_at_ms` for display. The daemon itself measures the 120 seconds on a
clock that keeps counting while the computer sleeps, and each accepted
announcement replaces the previous one. It does not
stop the daemon itself.

On Windows, `{"intent":"end"}` asks the daemon to finish its work and end
itself. Task Scheduler can only end a program at once, so `ck` sends this before
it falls back to `schtasks /End`. The daemon answers with `intent: "end"` and,
in `expires_at_ms`, the time when it has ended at the latest, 35 seconds later.
Then it does what a SIGTERM makes it do on macOS and Linux (see
[module-surface.md](module-surface.md#daemon-shutdown)) and exits with code 0. A
restart announcement that still counts decides which reason its modules hear. A
daemon on macOS or Linux, and an older one on Windows, refuses `end` with
`invalid_params`.

While an announcement counts, the daemon refuses an upgrade with
`upgrade_busy` and `detail.reason: "shutdown"`. Repeated announcements do so
for at most 10 minutes, counted from the first one of an unbroken series. A
series ends when its 120 seconds run out without a new announcement, or when an
upgrade or a shutdown starts. An announcement past this limit still marks a stop
within its 120 seconds as a restart.

If approved settings wait for a restart, an announcement also records that the
next start may use them. An upgrade that starts after the announcement stopped
counting withdraws this record before it stops anything. The new image then
starts with the active settings, and the approved ones keep waiting for a
restart. If the record changed or can't be removed, the upgrade is refused with
the same `upgrade_busy` reason.

### Approval cards on a paired device

The service asks a paired device to approve a settings change with a channel-0
`REQUEST` to `callosum`, the approval surface. The body is a `ConsentRequest`
(`subc_protocol::consent`): `protocol` (`consent/v1`), the whole `plan`, and
`plan_digest`, `base_revision` and `input_vector`, which repeat the plan's own.
The answer is a `ConsentResponse` with the same three members and a `decision`.

**Only the service sends such a card,** for changed settings files. A `config.apply`
never does: a plan that this computer can't ask about is refused with
`approval_surface_unavailable`.

**The surface has to list `consent.strict/v1`** next to `consent/v1` in its HELLO
`control_ops`, or it gets no card. No request has that name. It says that a yes
counts only for what the person could see: the surface refuses an approval of a
card with content that it can't describe, shows characters that hide or reorder
text in an escaped form, and never takes an old answer for a new one.

**A card can wait without an end.** The service files a card by itself for changed
settings files. The change waits until a person answers, also for days.

- **The surface says that it can do this** by listing `consent.waits/v1` next to
  `consent/v1` in its HELLO `control_ops`. It isn't an operation: the service
  never sends a request with that name.
- **The request** to such a surface has the optional member `waits: true`. The
  service keeps no timer for it, and the surface doesn't end the card by itself.
- **`replaces`**, also optional, is the `plan_digest` of a waiting card whose place
  this one takes.
- **`fresh_answer: true`** asks Connected Devices not to recover an earlier
  answer for this plan digest. The service sends it only to Connected Devices
  that named `approver.keys/v1`, when it files the same still-current plan again
  after a yes did not count. It uses a fresh request correlation, keeps the
  original deadline, and omits `replaces`. It files the card again at most three
  times on that deadline. If a yes is held while a key waits, the service does
  not file the card again while the key question is open.
- These members stand beside the plan, not in it, so they don't change the digest.
- **`answers` and `note`**, also optional and outside the digest, say in words what the
  two answers do. The service sends them only on a card about which a surface's usual
  words would mislead, such as [the one for a project's own
  files](#the-card-for-a-projects-own-files):

  ```json
  "answers": [{"id": "approve", "label": "Use the new settings"},
              {"id": "decline", "label": "Keep the approved ones"}],
  "note": "If you keep the approved ones, the file stays as it is and its new values have no effect.",
  "note_code": "leaves_the_file"
  ```

  - `answers` has exactly the two ids `approve` and `decline`, in either order. A surface
    goes by the id, never by the position. A `label` has 1 to 40 characters and `note` 1
    to 240. Each is one line of plain text.
  - A surface that gets anything else, such as another id, a missing one or a text that is
    too long, shows neither member and uses its usual words. So does an older surface that
    doesn't know them. `ConsentRequest::answer_words` in `subc-protocol` checks this.
  - `note_code` says the same as `note` for a surface that has its own words for it, in
    the person's language. `leaves_the_file` comes with the words above.
    `restores_the_file` says that a "no" puts the approved contents back; it stands alone,
    without `answers` and `note`, on the service's own cards for personal and workspace
    files and for its own settings (`daemon.jsonc`). A surface that doesn't know a code, or
    gets none, shows the words that were sent, or its usual ones.
  - They change nothing about what an answer means: the reply stays `approved` or
    `declined`.
- **Two places.** The service has at most two waiting requests out at once. One is for
  personal and workspace files, and one for a project. With more projects, the one that
  waited longest comes first, and the next one as soon as that is answered or withdrawn.
  While both are out, a new card can't take the place of an earlier one with `replaces`,
  because both would count until they are exchanged. The service then cancels the earlier
  one and sends the new one a second later.
- **An absent `waits`** means that the card has an end, as before: the service
  waits five minutes and then withdraws it. That holds for every card that
  belongs to a program's own `config.apply`, and for every surface that doesn't
  list `consent.waits/v1`.

**What the surface answers.**

| Answer | Meaning | What the service does |
| --- | --- | --- |
| `approved` | A person said yes. | Applies the plan if nothing changed. |
| `declined` | A person said no. Only ever that. | Puts the approved files back. A project's own files stay as they are. |
| `expired` | The card ended without a person's answer. | Leaves the files as they are. The change goes on waiting. |
| `ERROR` `approval_plan_too_large` | The plan doesn't fit on a card. | Files the changes of one module after the other if there are several. A single module's change isn't asked about again until it is a different one. `config.status` says that it is to be approved in the Alfonso app on this computer. |
| `ERROR` `approval_surface_unavailable` | Nobody can answer yet, for example because no phone is paired. | Asks again when the surface connects anew, and every five minutes while the change waits. |
| any other error, an unknown `decision`, or an answer that can't be read | No answer. | As for `approval_surface_unavailable`. |

A surface may answer `expired` to a request without `waits`, too. An older
service doesn't know the word and takes it as unanswered, never as a "no".

**A further change while a card is out.** The service waits until nothing has
changed for two minutes, and at the latest five minutes after the first such
change. Then it sends a request with the new plan, which holds everything that
waits, and with `replaces`. It sends no `CANCEL` for the earlier one: the surface
exchanges the cards and then answers the earlier request with `expired`. An answer
counts only for the digest it repeats, so a yes for the earlier card never
approves the new plan. If a file on the card itself changed, its plan is over, and
the service withdraws the card at once.

**When the service cancels.** For a card with `waits` it sends a `CANCEL` frame
with the request's correlation number only when it no longer wants the plan: it
was approved elsewhere, its files were put back or changed again, or settings
approval was turned off. The surface takes the card away and needn't answer. The
service never cancels because a request merely ends without an answer, for example
when it drains, stops or updates the surface's module, or stops itself.

**When the connection breaks** or either side starts again, the request is gone,
but the card isn't: the surface keeps it. The service files again when the surface
is connected and ready, at the latest a minute later, and with the same digest as
long as the files, the approved settings and the modules are the same. The surface
recognizes the digest, so nobody is alerted twice. If a person answered meanwhile,
it answers the new request at once. If no request with that digest has come two
minutes after the connection is back, it withdraws the card.

An answer that was given while the connection was down counts for the first request
with that digest only. A change that a person declined and that is proposed again
later is a new card.

**A waiting card holds up nothing.** No drain, stop or restart waits for it, and an
in-place upgrade of the service isn't refused because of it. The new service files
the card again.

**An older surface**, one without `consent.waits/v1`, may end a card by itself and
report that as `declined`. So the service ends the request first, after five
minutes. The files stay as they are and `config.status` goes on saying that the
change waits, but the service doesn't file the card again by itself. It does when
something changes, when the surface connects anew, and when the service starts.

The samples are in [`vectors/consent-waits-v1/`](../vectors/consent-waits-v1/).

### Paired device presence

For `operator.confirm` on a route stamped `reserved:callosum`, the daemon
sends a channel-0 `REQUEST` to `callosum` only if the route has one of these
harnesses:

- `fed-phone:<32 lowercase hex digits>` with build class `production`. The
  phone proves its build on each connection through App Attest.
- `fed-app:<32 lowercase hex digits>` without a build-class requirement. The
  desktop proves its hardware key at registration. Connected Devices reports
  `unavailable` with reason `no_key` if there is no proven key, and verifies
  the signature on each desktop approval.

The `callosum` connection must have a verified, ready registration that
advertises `presence-request/v1` in `capabilities.provides`. The summary-only
request body is:

```json
{"op":"presence.request","request_id":"<opaque random ID>","device":"<device fingerprint>","summary":"<confirm summary>","asked_by":"<asking module display name or ID>","expires_at_ms":1796688000000}
```

The daemon takes the bare `device` fingerprint only from the route stamp,
preserves the summary as sent, and supplies the confirmation delivery deadline
in Unix milliseconds. `callosum` replies with a `RESPONSE` on the same
connection and correlation:

```json
{"op":"presence.request","outcome":"unavailable","reason":"not_connected"}
```

`verified` confirms; `declined` returns `operator_declined`; `unavailable`
returns `operator_presence_unavailable` and preserves the optional `reason`.
An error, malformed reply, missing handler or lost connection also fails
closed (`phone_path_unavailable` if no reason was supplied); deadline expiry
uses `timeout`. The deadline is 285 seconds after the request arrived, so that a
module that waits 290 seconds, as older SDKs do, still gets this answer. Neither eligible route falls back to the computer prompt.
A request with [`answer_at`](#asking-only-at-this-computer) is never sent to
`callosum`; it goes to this computer's prompt on these routes too.
The daemon withdraws a pending request with an empty channel-0 `CANCEL` on
the original correlation. Late or duplicate replies do not decide another
request. Even when the routine shortcut allows trusted phones to confirm
declared operations without a prompt, paired desktop routes still require a
signed approval.

With [`presence-result/v1`](#presence-results), the result of a device-route
answer uses the `device` from the daemon's request, not from the reply. The
same applies to reviews on a paired device's route and directed questions
about a new approval key.

#### Review on a paired device's route

For a review, the same ready, verified `callosum` registration must advertise
both `presence-request/v1` and `presence-request-review/v1` in
`capabilities.provides`. The single-device `presence.request` adds `review`
(the unpadded base64url canonical bytes), `review_digest`, `computer_name` and
`opened_by`. The daemon supplies `computer_name` (`Unnamed computer` when it
has no display name) and sets `opened_by` to `your paired phone` for a
`fed-phone:` route or `your paired Desktop` for a `fed-app:` route.

Connected Devices delivers the review **only** to the device named by the
route binding. It is never offered to a local Desktop watch or any other
device, and it never falls back to a summary or an OS prompt. The reply is
[`presence.review_answer`](#paired-review-replies); its `device` on a decision
must match the fingerprint frozen from the route binding. If the device
cannot show the review, the module gets `operator_presence_unavailable` with
`detail.reason: "review_unsupported"`.

### Any-device presence

A summary-only `operator.confirm` raised on a route that did not come from a
paired device (for example, a command run on this computer) is asked in two
places at once, and the first final answer decides it. A request with
[`answer_at`](#asking-only-at-this-computer) is asked in the first place only.

1. **This computer**, through Verify it's you (Touch ID, Windows
   Hello, polkit), when it has one that can show a prompt. A computer with no
   person-facing session skips this place.
2. **The person's paired devices**, when the ready `callosum` registration
   advertises `presence-request-any/v1` in `capabilities.provides`. The daemon
   sends one channel-0 `REQUEST` without `device`:

```json
{"op":"presence.request","request_id":"<opaque random ID>","any_device":true,"computer_name":"<this computer's display name>","summary":"<confirm summary>","asked_by":"<asking module display name or ID>","expires_at_ms":1796688000000}
```

`computer_name` is the daemon's own display name for this computer, never a
value from the asking module. Connected Devices identifies the computer to
each device by its paired static key, not by this name. It sends every
eligible device its own notice for the one `request_id`: production phone
builds and paired desktops with a proven key, each on a watch that opted in to
any-device notices. An any-device answer is signed for the purpose
`cortexkit-operator-presence-any-v1`, so it can never satisfy a device-route
request, and a device-route signature can never satisfy it.

`callosum` replies once, on the same correlation:

```json
{"op":"presence.request","outcome":"verified","device":"<fingerprint of the answering device>"}
```

- `verified` with `device`: the first verified approval. The daemon confirms
  and records the answering device in the activity ledger.
- `declined` with `device`: a decline from any device ends the whole request
  with `operator_declined` (`detail.reason: "person"`).
- `unavailable` with a `reason` (`not_connected` when no device is eligible):
  only the local prompt remains. Closing a prompt on a device, an OS cancel, a
  failed unlock or a dropped device connection is never sent as an answer.

When the local prompt answers first, the daemon withdraws the remote request
with an empty channel-0 `CANCEL` on the original correlation, and Connected
Devices withdraws every device's notice. When a remote answer comes first, the
daemon cancels its local prompt. A late reply from the losing side changes
nothing. If the local provider cannot answer, the daemon waits for the paired
devices if they are still being asked. If they cannot answer or were never
asked, the local outcome and its reason stand as before, including
`operator_presence_unavailable` with `detail.reason: "no_presence"` when there
is no local session. If the devices were asked and nobody answered in time,
`no_presence` and `provider_error` become `timeout`, because a device could have
answered; a reason that names something to set up here stays. The per-module
and queue limits (`module_limit`, `queue_full`, `queue_wait`) apply to the
whole confirmation, not to each place. Shortcuts that confirm declared
operations without a prompt are decided before either place is asked, as
today. A `callosum` that doesn't advertise `presence-request-any/v1` never
receives this form, and the confirmation is asked locally only.

If the OS prompt doesn't return after withdrawal and a grace period, the
daemon stops asking on this computer until that call returns. A confirmation
that needs a prompt and cannot use a ready paired-device relay is refused with
`provider_stuck`. With a ready relay and an eligible request, only the devices
are asked. If nobody answers in time, the result is `timeout`, not
`provider_stuck`. The old OS prompt's late answer does not count, and a local
prompt does not join a question that is already open on the devices.

#### Presence results

When a ready, verified `callosum` advertises `presence-result/v1` in
`capabilities.provides`, the daemon sends a best-effort channel-0 `PUSH` on
that connection after deciding whether an answer counted. This applies to
`presence.request` and `presence.review_answer` replies, not the `consent/v1`
settings cards. For an any-device request, `device` comes from the reply:

```json
{"op":"presence.result","request_id":"<presence.request ID>","device":"<32 lowercase hex digits>","counted":true}
```

`counted: true` means the daemon took the device's yes or no. With
`counted: false`, `causes` contains at least one entry from `subc`:
`approval_key_waits`, `approval_key_unknown`, `approval_proof_invalid`, or
`answered_elsewhere` if the request had already been decided or ended. There
is no `causes` member for a counted answer and no summary, key or proof in the
push. No result is sent for a malformed or unavailable reply, a reply without
an identifiable device, or a request that ends without an answer. After the
RPC is cancelled or expires, new replies on it are ignored; a reply already
accepted on that RPC can still get `answered_elsewhere`. Delivery is not
retried, so a missing push does not tell the module whether the answer counted.

#### Review on a local route

A local review is offered to eligible [Desktop watches](#desktop-review-watch-and-answer)
and to Connected Devices at once. The daemon sends the any-device
`presence.request` only to a ready, verified `callosum` registration that
advertises both `presence-request-any/v1` and `presence-request-review/v1` in
`capabilities.provides`. For a review this form adds `review` (the unpadded
base64url canonical bytes), `review_digest` and `opened_by`, retains
`any_device: true`, and has no `device`. Older registrations see no review
traffic, and the daemon never retries as a summary-only confirmation.

Before relaying either form, Connected Devices verifies the bytes and header
as described in [Operator review](#operator-review), including matching
`opened_by` to the canonical header. It delivers only to eligible devices
that opted in to reviews and whose announced body limit fits the notice.
`scope` is part of the device's signed statement only (`any` for this form,
`device` for the single-device form), never a daemon frame field.

#### Paired review replies

Connected Devices replies on channel 0 with a `RESPONSE` on the original
correlation using `presence.review_answer`, not `presence.request`:

```json
{"op":"presence.review_answer","request_id":"<request ID>","review_digest":"<64 lowercase hex digits>","outcome":"verified","device":"<32 lowercase hex digits>"}
```

`verified` is an approval; `declined` is an explicit decline. Both require a
valid `device` fingerprint (32 lowercase hex digits). `unavailable` carries
`reason` instead of `device`, for example `not_connected` when no device is
eligible. A decision counts only from the ready, nonce-proven registration on
the original correlation with matching `request_id` and `review_digest`. A
legacy, malformed, mismatched, unavailable or late reply is a failed leg,
never an approval or a person's decline. If the review ends while the leg is
pending, the daemon withdraws it with `CANCEL` on the original correlation.

### In-place upgrade receipt

`daemon.upgrade_in_place` asks the daemon to replace itself with the build at
its own executable path, keeping opted-in modules running (see
[module-surface.md](module-surface.md), "Daemon upgrade in place"). It is refused
with `upgrade_busy` while an approval of settings or their publication, or a module
spawn, swap, drain or restart, is in progress, so nothing irreversible is left
half done. During the switch the daemon holds an upgrade fence: it stops
admitting new client requests and `route.open` calls, refuses them with
`module_reloading` and `detail.reason: "daemon_upgrade"`, and lets work
already admitted settle before the new image starts.

The `exec_started` reply to `daemon.upgrade_in_place` includes three diagnostic
fields:

- `refusals_tracked`: data `REQUEST` and `route.open` refusals issued by the
  daemon's upgrade fence. Other refusals are not tracked.
- `refusals_unconfirmed`: tracked refusals that were lost or not confirmed
  flushed by the deadline.
- `settled_in_time`: whether all tracked work, readers and flushes settled by
  the deadline. This can be true even when a known loss was counted.

These fields do not determine whether a request is safe to retry. If a client
misses its refusal and sees the connection close during cutover, it treats the
request's outcome as unknown.

### Which file a person drags

On macOS, Alfonso Desktop shows a program that needs a permission, and the person
drags it into System Settings. The reply of `permission.setup_resolve` names that
file:

```json
{"op": "permission.setup_resolve", "install_id": "…", "program": "ck-cerebellum-fda",
 "path": "/Users/example/.local/share/cortexkit/apps/cerebellum/Browser and Computer Use.app/Contents/MacOS/ck-cerebellum-fda",
 "sha256": "…", "device": 16777234, "inode": 345, …}
```

`path` is always a regular file, and `sha256` and the file identity are those of this
file. When `bin/<program>` is a link to the program in the module's own app, `path` is
the resolved path inside the app. A link to anywhere else is refused with
`installation_unverified`.

A reader finds the app from `path`: if it ends in
`/<Name>.app/Contents/MacOS/<program>`, the app is the folder `<Name>.app`. macOS shows
the program under that name, so this folder is what the person should drag. Otherwise
the program is a plain file, and the person drags the file. In Rust,
`PermissionSetupResolveReply::app_path()` does this. The reply has no member of its own
for the app, because readers of this reply refuse members that they don't know.

A sample is in
[`vectors/permission-setup-v1/`](../vectors/permission-setup-v1/README.md).

### Private staged in-place upgrade (Linux and macOS)

A local parent can use `ck --subc <connection-file> daemon upgrade --in-place
--staged-sha256 <hex>` to request review **before** placing a candidate. This is
an unadvertised parent protocol, not an interactive CLI command or an SDK API.
It requires exactly one explicit `--subc`; an environment default is not a
selector. The digest is the candidate's 64 lowercase SHA-256 hex digits. A
pre-feature serving daemon cannot supply this handshake. Moving that service to
a version that supports the handshake needs a separate operator decision; this
protocol does not fall back to `daemon.upgrade_in_place` or start a service.

**Bind and serialize the installation.** The parent must serialize every writer
to the installation, including legacy placement, from before starting ck through
reconciliation. The daemon binds each approval to its connection and serializes
commits, but it does not coordinate writes to the installation. Pin a trusted,
stable local connection file for the intended service. Before starting ck,
authenticate to that file's first
loopback endpoint and check `server.describe`: the PID must match the intended
daemon and the record, and `counters.daemon_identity` must name the intended
startup executable and report the digest of the original installed bytes. Pin
the full validated record (including daemon ID and ordered endpoints), the
service identity, and the original file. Keep authentication data private. Stop
if this binding cannot be assured.

**Pipes.** ck's stdin and stdout must each be a pipe (a FIFO), and a dedicated
one. A socket, a file or a terminal is refused before the service is contacted.
Some runtimes, Node among them, give a child process sockets by default. With
the wrong stdin, the parent reads the ordinary refusal line with the reason
`staged_upgrade_requires_pipes` and sees exit 3. With the wrong stdout ck can't
write that line, so the parent reads nothing and sees exit 5. ck prints the same
refusal on stderr in both cases.

**Approval and dispatch.** Read bounded JSON lines from stdout. On one
authenticated connection ck checks both
advertised operations, `daemon.prepare_upgrade` and `daemon.commit_upgrade`,
then prepares with the candidate digest. Only a complete matching line
`{"state":"approved","attempt_id":"A","executable_sha256":"D"}` permits
placement. Before placing, recheck the same full record, authenticated service
identity, original file, and ck process and pipes as far as observable. An
attempt ID and digest do not identify an installation. If anything changes
unexpectedly, do not place or commit. The parent alone places the candidate;
after placement it sends the seven bytes `commit\n` once as the first stdin
line. No shell, command, executable path, key, or token is accepted on stdin.

The service refuses a prepare for everything it would refuse a commit for:
another upgrade, a shutdown or planned restart, a settings change or open
an approval of settings, a module that is starting, stopping or being replaced, and a
module process it could not yet settle. It checks before asking anyone and again
before issuing the approval, with the same code and `detail.reason` as a commit.
Such a refusal changes nothing, so a later prepare can be tried once the cause
is gone. Work that starts after the approval can still refuse the commit. The
service checks its own startup path too: if the parent replaced the file and the
commit was refused, the original file must be back before another prepare.

The prepare request has a 300-second deadline including send. The separate
grant lifetime starts at the winning decision, **not** at the approved line. It
lasts five minutes of elapsed time, including time the computer spends asleep;
`expires_at_monotonic_ns` is on the clock that counts sleep (`CLOCK_BOOTTIME` on
Linux, `CLOCK_MONOTONIC` on macOS).
Placement and dispatch have only the remaining time. Keep reading stdout, and
keep stdin open: if either pipe closes while the prompt is open, ck closes its
connection and the service withdraws the prompt, so a later answer has no
effect. Closing one later, or losing the binding, before dispatch can prevent
the commit. Once a send may have begun, loss of a
pipe or connection cannot cancel it. Describe, prepare and commit each use a
fresh correlation on the issuing connection; see the
[control channel reuse rule](wire-contract.md#1-envelope).

**Last check before the switch.** The service hashes the placed file again and
checks that its startup path still names that file, then starts it. On macOS the
start itself uses the path, so a program running as the same user that replaces
the file in the instant between the check and the start could still have its
file started. The one-call upgrade has the same tiny window. The new program
measures its own digest before it takes over and starts cold if it isn't the
verified one, and `server.describe` reports only the digest it measured.

**Reconciliation.** ck reads at most one commit reply (120-second deadline),
then polls read-only for up to 60 seconds when it needs completion evidence.
It rereads only the original connection-file path and authenticates to its
current first loopback endpoint. An `exec_started` receipt is not success.
Success needs the exact approved attempt ID, original PID and startup path,
the candidate digest in the live identity, the expected build if a matching
receipt supplied one, and no blocked modules in the upgrade report. Every module
the receipt named as carried or restarting must be in that report as resumed or
restarted; a carried one may have been restarted instead. Modules
that the report says resumed or restarted must also be running and live in
`supervisor.list`. A missing module, like any incomplete evidence, is polled for
until the deadline and then reported as unknown. A blocked module may still
recover, so it too is reported only at the deadline. A cold failure
needs a different PID, startup at or after the commit call, and a matching
failed `daemon_restarted_cold` attempt. An unrelated report, even a newer
success, is not evidence for the approved attempt.

A commit error is final only when the service is certain to send it before any
hand-over: `upgrade_not_prepared`, `upgrade_in_place_unsupported`,
`upgrade_executable_mismatch`, `upgrade_signature_mismatch`,
`upgrade_target_incompatible`, `config_gated`, `unsupported_control_frame`, and
`upgrade_busy` with `detail.reason` `settings`, `module_lifecycle`,
`retained_children` or `correlation`. `upgrade_failed` reports a hand-over that
failed. Any other error, including `upgrade_busy` with `upgrade` or `shutdown`
and codes ck doesn't know, is polled for instead.

Expect exactly one terminal stdout line:
`{"state":"final","phase":"…","outcome":"…","attempt_id":…,"reason":…,"detail":…,"serving":…}`.
The ID is null before approval and is otherwise the exact approved ID. The
reason is a nonempty diagnostic on failure and null on success. `detail` is the
service's `detail.reason` for a refusal that had one, for example `settings`
for `upgrade_busy`, and otherwise null.

`serving` says what runs at the end. It is null on success. On every other line
it comes from one last read-only `server.describe` on a fresh connection, judged
by PID and executable digest together:

| `serving` | Meaning |
| --- | --- |
| `original` | The same process as before, running the same program. |
| `candidate` | The program that was to be installed, in the same or a new process. |
| `other` | Anything else, including a new process running the original program. |
| `unknown` | No service answered with its own digest within about 10 seconds, or ck stopped before it had identified the service. |

**What the parent may do.** It may put the old files back only when `serving` is
`original`. It never restarts or starts a service on its own because of an exit
code. For any other value, stop and leave the installation to a person.

| Phase / outcome | Exit | Usual `serving` | Meaning |
| --- | ---: | --- | --- |
| `prepare / refused` | 3 | `original` | Known preflight or explicit prepare refusal; no placement. |
| `prepare / unknown` | 5 | `original` | No usable approval; no placement. |
| `placement / not_sent` | 6 | `original` | Approved but no commit sent; files may have changed. |
| `placement / unknown` | 5 | not `original` | No commit sent, but the connection was lost or its file changed after approval, and the original program isn't known to be running. The service may have been restarted into the placed file. |
| `commit / rejected` | 7 | `original` | Refused before any hand-over; placement may have occurred. |
| `handover / failed` | 4 | `original` | The old program couldn't hand over and kept running. |
| `handover / failed`, reason `daemon_restarted_cold` | 4 | `candidate` | The hand-over failed after the switch, and the service then started from its startup path. The new program runs, but it didn't take over the running modules. |
| `health / failed` | 4 | `candidate` | The new program runs, but at least one module is still blocked. |
| `commit / unknown` | 5 | any | Dispatch possible; no conclusive matching evidence. |
| `health / upgraded` | 0 | null | The new program serves and all its modules run. |

The third column is what to expect, not a guarantee: decide by the value on the
line. A connection that was lost after approval is `not_sent` with exit 6 only
when the last look finds the original program still running.

Exit 0 means that the new program serves and that every module it took over or
restarted is running and registered. It doesn't mean that all modules are
healthy: a running module can still report failing health. Check module health
separately if the installation requires it.

If the terminal line cannot be delivered, ck exits 5. Missing, truncated,
inconsistent or unexpected output or exit means stop for reconciliation. No
approval means no placement; no uncertainty authorizes retry, undo, launch,
or restart. The isolated test driver in `crates/subc-core/tests/common/staged_parent.rs`
uses private fixtures, not a deployment script.

### A release replaces the service without a question (Linux and macOS)

`ck upgrade` and `ck upgrade --undo` run the same prepare and commit in their own
process, without the two pipes. They send `daemon.prepare_upgrade` with
`"release": true`. The service then looks the digest up in the signed release
lists it keeps and asks nobody, because a published CortexKit release is what the
person started the update for. A service that takes such a request lists
`release-upgrade/v1` in `server.describe.capabilities`. Send the member only then:
an older service ignores it and asks the person.

A release is admitted when all of this is true:

- a release list with a valid signature names the digest as the service program
  (`ck-subc`) of the core release for this kind of computer;
- a current list knows the version, and none has withdrawn it. "Current" is
  relative to the newest list the service has seen since its cold start, so
  deleting that list doesn't bring an older one back;
- the version is newer than that of the running service, or the program is
  exactly the one that handed over to it, which is an undo.
  `counters.replaced_executable_sha256` names that program.

Anything else is refused with `upgrade_release_refused`, which is final, and never
turned into a question. `detail.reason` is `not_listed`, `not_newer`, `withdrawn`,
`no_current_list`, `too_many` or `last_check_failed`. Where
`confirm_module_control` is on, an admitted release is still asked about, as
every start and stop is there. At its startup path the service accepts the
requested release as well as its own program, so a commit that was refused as
busy can be prepared and tried again after placement. The checks of the file at
commit are the same as for every other upgrade.

**What this gives a program of the same user, and what bounds it.** Such a
program can already stop the service, replace its program and start it cold. What
a hand-over would give it on top is the connections of the carried modules, and
only if it wins the race described above, between the last check and the start.
Nobody is asked now, so the number of tries is limited:

- After three releases have replaced the service without a question within 24
  hours, further ones are refused (`too_many`).
- After an upgrade that found another file at the last check, or whose start
  failed, all are refused (`last_check_failed`).

Both are part of the hand-over record and pass from one service to the next, also
through upgrades that a person confirmed. Only a cold start begins again at zero.
While either applies, the service doesn't list the capability. A withdrawal that
is in no list on this computer isn't known here.

**When `ck` restarts the service instead.** It does so once, and through the
service manager, which ends the old process first:

- no service answers, or it doesn't list the capability;
- the new program would lie at another path than the running one, the service
  manager needs another definition, or the message server's settings change;
- prepare or commit is refused with a final code. `upgrade_busy` is tried again
  for two minutes first;
- the hand-over failed and the old service goes on, or the new one can't settle a
  module's old process (`blocked`).

If the person says no or can't be asked, the update ends, and the service isn't
restarted instead. If nothing proves how a hand-over ended, `ck` looks for
evidence for up to 15 minutes. Then it stops with an error, having started
nothing, and the next `ck upgrade` finds out what happened.

An undo goes this way only if it puts back nothing but programs of the service's
own release, their notices, the records and the release list. For databases,
settings, the service definition or the program of a module it stops the service
first, because the service holds those files.

The message servers `nats-server` and `nats-hub` are carried over with the program
they were started from. When the update replaced that program, `ck` restarts them
after the hand-over.

## 5. Module requests to the daemon

A module sends these on the connection it registered with `HELLO`; the same
request from a connection that has not registered is refused `not_registered`.
`HELLO_ACK.subc_ops` lists them together with the client operations of
section 2. The module's own HELLO `control_ops` declares the optional control
operations it serves: every registration is treated as granting `route.bind`
and `route.status` (`MODULE_BASELINE_CONTROL_OPS` in
`crates/subc-daemon/src/control/module_operations.rs`), and the daemon sends `health.check` only
to a module that lists it. After registration, early `health.check` requests can
credit an `ok` reply as readiness without waiting for the normal health cadence.
They do not count other replies or timeouts as failures.

| Op | Kind | Purpose |
| --- | --- | --- |
| `route.status` | Push | Report a status string for one of the module's routes, read back by `route.poll`. |
| `module.drain_ready` | Request | On channel 0, `{"op":"module.drain_ready"}` ends an accepting module restart or reload, or signals that a v2 primary is ready for daemon shutdown. The daemon echoes the op on success (including repeats during an ordinary accepting drain), or replies `invalid_request` if this connection has no accepting drain. |
| `module.drain_waiting` | Request | On channel 0, `{waiting: [{kind, phase?, since_ms}], more?}` replaces the primary's anonymous work summary during an accepting restart or reload. The daemon echoes the op on success. A wrong connection or inactive drain gives `drain_not_accepting`; a wrong body or a second report within one second gives `invalid_request`. Send only after `HELLO_ACK` advertises `drain-waiting/v1`. |
| `module.restart_self` | Request | Ask for one planned restart of the calling module, for new settings or a newly granted OS permission (below). |
| `catalog.update` | Request | Replace the module's `provides` roles, optionally its capability declaration, and optionally its readiness, without re-registering. Test: `catalog_update_refreshes_catalog_without_disrupting_bound_routes` (`crates/subc-core/tests/catalog_update.rs`). |
| `catalog.update_role_declarations` | Request | Replace the module's complete `role_declarations` map, or clear it with `{}`, without changing provider roles, capabilities or readiness. Served since daemon 0.44.9. |
 | `supervisor.live_roots` | Request | Count live and pending routes per canonical project root, also including the workdir of each bound scoped route. A route contributes once when both paths match. |
 | `config.fleet_deliver` | Request | Deliver fleet setting records with the fleet's device keys; reserved key registry module only (section 5.2). |
 | `config.edit_note` | Request | Say who changed a settings file; the Agent Foundational Toolkit only ([Who changed a settings file](#who-changed-a-settings-file)). |
| `trust.keys_get` | Request | Return the stored signed list of CortexKit signing keys, or refresh it first with `"refresh":true`. [Signing key list](#signing-key-list) has the request, the reply and when a daemon serves the operation. A daemon that keeps no list refuses a module with `not_available`. |
| `scope.sync`, `scope.apply`, `scope.describe` | Request | Register, change and read scopes. See [`scopes.md`](scopes.md). |
| `scope.watch` | Subscription | Snapshot and follow the lifetime of selected scope epochs (below). |
| `config.declare`, `config.get`, `config.applied` | Request | Declare a settings schema, fetch an approved or live view, and acknowledge a delivered attempt. |
| `operator.confirm` | Request | Ask the person to confirm one in-flight write, optionally with a review (section 5.1). |
| `operator.review_ready` | Request | Read the current availability hints for operator review surfaces (section 5.1). |
| `permission.setup_show`, `permission.setup_withdraw` | Request | On macOS, ask an attached Alfonso Desktop to help the person give this module a macOS permission, or take the request back. Refused `desktop_unavailable` when no trusted Desktop is watching; a reply never says whether the permission was given. |
| `app.launch_suspended` | Request | On Windows, start a desktop app suspended and transfer limited process and thread handles to Browser and Computer Use. |
| `app.launch_settled` | Request | Report whether the module resumed or terminated that launch. |

**A restart that a module asks for.** A module declares its settings once, at
its start. When a person adds something that needs new settings, such as an
add-on package, the module sends
`{"op":"module.restart_self","reason":"declaration_changed"}` and gets
`{"op":"module.restart_self","state":"scheduled"}` at once. The daemon takes the
module from the connection, so the request names none. `reason` is an open
string of at most 64 bytes. Use `os_permission_granted` when a person granted an
OS permission that only a new process can use. The old process's terminal
record (`ck module status`, `supervisor.terminals`) keeps the latest request's
reason. See the [module's duties](module-surface.md#a-restart-the-module-asks-for)
when using the operation.

The restart is the one that `supervisor.restart` does, with the same drain and
the same `restart` reason on the routes, but it leaves the crash budget as it
is: it neither spends from it nor gives it back. For a module configured with
`overlap: "safe"` the daemon does a `supervisor.swap` instead, so callers see no
gap. If the swap's candidate fails, the old process goes on and the request is
over.

The daemon waits with the restart while an update by `ck upgrade` or `ck setup`
runs, a restart of the daemon is announced, a rescan, an approval or a person's
command holds the supervisor, the module itself starts, drains or swaps, or an
exclusive module isn't ready yet. A module can have up to three self-requested
restarts or swaps for `os_permission_granted` in ten minutes. The separate
limit for `declaration_changed` and other reason strings is one in ten minutes.
A failed swap also counts. The ten minutes run from the end of each restart or
swap.

Several requests waiting when the daemon starts the restart become one. It
counts once for each limit those requests use, even though the terminal record
shows only the latest reason. If either limit is reached, the restart waits
until both allow it; the reply is still `scheduled`. Any newer process fulfils
older requests, no matter who restarted the module. A stop or disable forgets
waiting requests. An in-place upgrade of the daemon restarts a module with a
waiting request instead of carrying it over. The limits then start afresh.

An older daemon that supports `module.restart_self` accepts
`os_permission_granted` as free text and replies `scheduled` if it can accept
the request. Its original limit of one restart in ten minutes covers all reasons.

| Refusal | Cause |
| --- | --- |
| `invalid_control_body` | `reason` is missing or longer than 64 bytes, or the body has another member. |
| `not_registered` | The connection has not registered a module. |
| `not_supervised` | The daemon didn't start this process. |
| `restart_self_refused` | `detail.reason` is `candidate` (a swap candidate before its cutover), `draining` or `stopping`. |
| `busy` | The daemon can't confirm the module's current launch yet. Retry. |

With settings approval on, the new process's `config.declare` is decided as after
any restart. If its program file isn't approved, the old process keeps running
and the request waits. Tests:
`a_request_is_one_planned_restart_that_leaves_the_crash_budget` (`crates/subc-daemon/src/control/self_restart_tests.rs`),
`the_ten_minutes_count_across_the_restart` (`crates/subc-daemon/src/control/self_restart_tests.rs`),
`a_module_that_declares_more_after_its_restart` (`crates/subc-core/tests/restart_self.rs`).

**Windows desktop app launches.** On Windows, a ready daemon advertises
`app-launch-suspended/v1` in `HELLO_ACK.subc_capabilities` only for the current
verified Browser and Computer Use registration. The module uses its legacy in-job
launch only when that capability is absent. Once advertised, every refusal is
returned to the caller; no error reply triggers fallback. Non-Windows daemons
refuse either operation with `unsupported_platform`. These operations do not
change `app.open`.

Only Browser and Computer Use may ask from its current supervised registration
channel. A legacy TCP registration cannot use these operations: its launch nonce
does not prove the connection belongs to the recorded process. Windows captures
that proof on the local named pipe, which does not accept module registrations.
On channel 0 of the supervised registration, send
`{"op":"app.launch_suspended","image":"…","arguments":[],"working_directory":"…"}`
with absolute image and working directory paths. `arguments` must be empty: the
daemon refuses a launch with arguments with `app_arguments_not_allowed`. The
reply contains `launch_id`,
`pid`, `creation_time` (Windows FILETIME ticks), `process_handle`, and
`thread_handle`. The two non-inheritable handles are valid only in the requesting
module process; it owns and closes them. The process handle grants
`PROCESS_QUERY_LIMITED_INFORMATION`, `SYNCHRONIZE`, `PROCESS_TERMINATE` and
`PROCESS_QUERY_INFORMATION`. The last right lets the module compare the mapped
image through `ProcessImageFileMapping` using its own executable handle with
`FILE_EXECUTE | SYNCHRONIZE` access. Application policy remains with the
module. The daemon refuses an image in the user's temp folder, CortexKit's data,
config or staging folders, or the requesting module's data folder with
`image_not_allowed` naming the matching rule. A program file may have several
names (hard links), as most programs that come with Windows do: one in
`System32` and one below `WinSxS`. The daemon then reads all of them, and every
name must lie outside those folders. It refuses the file if it has more than 64
names, if a name can't be read, or if the names don't add up to the file's link
count. It checks final paths, before the start and again once the suspended
process exists, and confirms that the held executable is the image actually
mapped into that process.

The folder check is narrow, not a guarantee. On Windows, modules run with the
person's own account rights, so a compromised Browser and Computer Use could save
a program in another folder, such as Downloads, and ask for it; such a module can
already start programs in other ways. The daemon itself lets only Browser and
Computer Use's verified registration ask, refuses arguments and the folders
above, and logs every launch with its image, requester and outcome. The rest is
up to the module: its app policy offers only Start menu apps and excludes script
hosts such as Command Prompt and PowerShell, and the person approves each app
before Fonsos use it.

The daemon creates the app outside its root job and the module's job, atomically
placing it in a fresh per-launch job with kill-on-close. Descendants stay in the
job unless they explicitly request breakaway. The module checks the
app, then resumes it or terminates it with the supplied handles. On the same
registration, send `{"op":"app.launch_settled","launch_id":"…","outcome":"resumed"}`
or use `"outcome":"terminated"`. Success replies with `{}`. Settle, connection
loss, graceful shutdown, and the 30-second deadline reconcile the actual state:
cleanup ends an app that is still suspended, or clears the pending job's kill
limit for a running app.

An error reply to `app.launch_suspended` means no app is left behind. If the
daemon had already created the app, it ends it and hands the module no handle to
close. The one exception is a handle the daemon had copied into the module and
could not close again; the daemon logs that. Only an error reply proves this. If
the request ends without a reply, for example because the connection closed, the
module can't tell whether an app was created, and the cleanup above ends one
that is still suspended.

Windows retains job membership after release; membership alone does not mean the
app is in the daemon's or module's job. If the daemon exits abruptly after the module
resumes the app but before the daemon releases the pending job, Windows closes
that app too. The daemon records the launch before replying and sweeps pending
records at startup, checking process and primary-thread identity before cleanup.
If the matching process is still alive but the daemon cannot safely end it,
the daemon warns and keeps its record. The daemon logs refusals without arguments.

**Live provider role updates.** A named operation's read/mutate kind is fixed
for the life of its registration. `catalog.update` may add or remove management
operations and tools, or edit their descriptions and schemas. It cannot change a
management operation's `kind` or a tool's `execution_mode` for a name already
advertised in that role, even if a previous update removed the name. The daemon
refuses the whole update with `catalog_update_frozen_field` and leaves the
catalog and its generation unchanged. To change the kind, restart the module
and send a new `HELLO`.

**Project settings delivery.** Modules may receive `config.changed {project_id}`
after declaring on a delivery connection, even if they have not yet requested
that project. The push is a hint: fetch the view with `config.get {project_id}`.
For a deliverable view with an attempt, send `config.applied` with the same
project ID and attempt. A pending project generation waits for its reviewed
user generation to be active with no pending user generation. User ACK wakes
waiting projects; a failed user basis fails its dependent pending project views.
A project NACK (`config.applied` with `result: "nack"`, the module refusing the view) keeps that
project's last active view and does not affect other tuples, route policy, or
process recovery.

**When a `config.applied` gets no reply.** A delivered attempt (user or project)
belongs to the connection that fetched it. The daemon waits 30 seconds from
the flushed `config.get` reply for its outcome. If none arrives, it records a
NACK for that attempt and never offers the same attempt again; a later
`config.changed` is only a hint to fetch. So a module whose ACK or NACK got no
usable reply keeps its report and, on the same connection and within those
30 seconds, fetches the view again with a short backoff. If the view still
shows the same module or project, generation and attempt as pending, it sends
the same outcome again. If it shows that generation active, or no attempt or a
different one, the earlier outcome landed or the attempt has ended, and the
module follows the view it now has. The daemon ignores a repeated, stale or
wrong-generation outcome and leaves the active and pending settings unchanged; the reply to a resend does
not say whether the earlier outcome landed, so read the result from the
refreshed view. After a reconnect the old
attempt is gone: apply and report the attempt the new connection receives.

A known project without its own tuple receives the active user view with the
requested `project_id` and no attempt. On an unstamped install a project get
reads the current registry entry and layer files, validates the tuple without
`config.review`, and returns `generation: 0` and `status: "unstamped"`; fallback
requires that the applicable workspace and project files are absent. An
attempt-less view does not need an acknowledgement. Every two seconds the
unstamped poller checks requested projects for file and registry changes. A
valid change notifies that project's requesting connections; a failure leaves
its last good view and can report `file_error` on its watch row. A bare
`config.get` does no project root I/O.

### Scope lifecycle watches

On a module's registered connection, send a channel-0 subscription `REQUEST`:

```json
{"op":"scope.watch","scopes":[{"scope_ref":{"owner":{"kind":"reserved","module_id":"owner"},"ref":"session"},"epoch":7}]}
```

The daemon advertises `scope.watch` in `HELLO_ACK.subc_ops`. The request is an
immutable set of at most **256 selectors**, and each connection may hold at most
**16 active scope watches**. Either limit refuses with `scope_watch_limit_exceeded`;
a repeated active correlation is `duplicate_subscription`. Duplicate selectors
count toward the input limit but appear only once in the snapshot. To add to or
replace a set, cancel the old watch and reopen; no update operation exists.

The first frame is a nonterminal `RESPONSE` (without `LAST`), with the same
channel, epoch zero and correlation id:

```json
{"op":"scope.watch","scopes":[{"scope_ref":{"owner":{"kind":"reserved","module_id":"owner"},"ref":"session"},"epoch":7,"status":"live"}]}
```

Every selected epoch reports `live`, `ended`, `superseded` (also `by_epoch`), or
`unknown`. The snapshot and subscription are captured atomically. Later terminal
transitions are `STREAM_DATA` on the same correlation:

```json
{"op":"scope.watch","event":"superseded","scope_ref":{"owner":{"kind":"reserved","module_id":"owner"},"ref":"session"},"epoch":7,"by_epoch":8}
```

`ended` means the scope ended, including expiry; `superseded` means a newer epoch
of that ref became live. `by_epoch` is absent for `ended`. Each selector gets at
most one push, retaining its first terminal event even if egress is blocked and
the ref changes again. Already-terminal snapshot entries are not pushed again.
Same-epoch changes, including re-parenting a worker under a moved head, do not
end that worker and produce no event for it. See [`scopes.md`](scopes.md#5-reading-scopedescribe-and-scopewatch).

Reader admission is exactly `scope.describe`'s: a registered module connection
is required, and its existing per-owner reader gate is reused. A denied selector
is always `unknown` and emits no events, before or after its scope ends. Unknown
also covers a ref the daemon has never seen, lost tombstones after eviction or a
restart, and an epoch newer than any known one; it is not evidence of an ending.

As with `catalog.watch`, channel-0 `CANCEL` aborts the task without an ordinary
reply, connection cleanup removes its watches, and neither watch consumes a
routed request/watch credit. Producers never wait for egress while holding scope
or forwarding locks. Reconnect ends the feed: register again and open a new
watch to get a fresh snapshot; there is no replay cursor or persistent history.
Rust modules use `ModuleHandle::scope_watch`, inspect `ScopeSubscription.initial`,
and read pushes with `next`; dropping or unsubscribing cancels. This is not a
consumer-connection API. The TypeScript provider currently has no registered
scope reader/stream API, so its scope watch SDK remains a follow-up.

Tests:
- `scope_watch_wire_shapes_require_op_and_accept_future_fields` (`crates/subc-control/src/scope_watch.rs`).
- `scope_watch_live_scope_gets_ended_exactly_once` (`crates/subc-daemon/src/scope_watch_tests.rs`).
- `scope_watch_slow_consumer_retains_first_ended_and_superseded_events` (`crates/subc-daemon/src/scope_watch_tests.rs`).
- `scope_watch_child_survives_head_epoch_move_without_push_or_route_drain` (`crates/subc-daemon/src/scope_watch_tests.rs`).

### Live role-declaration updates

Send a channel-0 `REQUEST` on the module's own HELLO-registered connection:

```json
{"op":"catalog.update_role_declarations","role_declarations":{"media-provider/v1":{"engines":["image"]}}}
```

The map replaces the whole registered map, not individual entries; keys absent
from the replacement disappear. `"role_declarations": {}` clears it. After the
daemon replies `{"op":"catalog.update_role_declarations"}`, `catalog.list`
serves the replacement (an empty map is omitted from catalog entries). The body
does not name a module: ownership comes only from the registered connection.
`catalog.update` still leaves role declarations unchanged.

The daemon advertises `catalog.update_role_declarations` in `HELLO_ACK.subc_ops`.
Check that exact op, not `catalog.update`: older daemons refuse an unknown op
rather than silently accepting an unknown member of `catalog.update`.
Rust's `ModuleHandle::update_role_declarations` returns
`CatalogUpdateError::NotSupported` without sending when the op is not advertised.

Refusals are channel-0 `ERROR` frames and leave the previous map unchanged:

| Code | Meaning |
| --- | --- |
| `not_registered` | The request is not on the module's own registered connection. |
| `invalid_control_body` | The request body is malformed, including a missing `role_declarations` member. |
| `invalid_role_declarations` | The member is not an object, a key violates capability-name grammar, a value is not an object, or the whole map exceeds 16384 compact JSON bytes. The error message names the failed rule. |

The map follows the same shape, key and byte-limit rules as HELLO. Unlike HELLO,
which drops a bad map with a warning and continues registration, live updates
are refused. Role-specific object contents remain opaque to the daemon. The Rust
SDK preserves validation refusals as `CatalogUpdateError::Rejected(ErrorBody)`.

### 5.1 `operator.confirm`

A module serving a route may ask the person to confirm a write before doing
it. The daemon accepts the request on any connection but refuses it unless the
conditions under `operator_request_not_permitted` below hold. The request names
a `summary` and the caller's `route_channel` and `route_epoch` on the module's
connection. It may also attach a [review](#operator-review) or name a program
behind the caller with the optional `asked_over` object. Only
`outcome: "confirmed"` confirms, and a review confirmation must carry the
binding fields described below.

`asked_over` contains a `route_channel` (unsigned 16-bit) and `route_epoch`
(unsigned 32-bit) as numbered on the **opener module's** registration connection.
It does not contain a module ID: the daemon uses the asking route's verified
module opener and looks up the address only on that module's current
connection. The named route must be live, unscoped, and opened by a direct local
program, not a module or paired device. Otherwise, or if the object is malformed,
the service ignores the member and proceeds as if it were absent.

When accepted, `asked_over` selects the local program for the terminal or
desktop prompt and its “requested by” label. The audit still names the asking
module and records the named program's connection as `asked_for_connection`.
Permissions, shortcuts, and grants still apply to the asking route, and the
stricter `dangerous_from_terminal` decision on the two routes wins. Closing
either route withdraws the question.

If you pass on a verification cause to the caller, keep the entry unchanged,
including `module: "subc"`.

A summary-only request with `kind: "operation"` and an `operation` in the
manifest's `confirm_operations` may use the audit-gated shortcut on trusted desktop app
or phone routes. With `routine_actions: "no_prompt"`, a Direct route (one
opened by a client that is neither a module nor a trusted app or phone) may
also use it, but only for `routine_operations`; the ledger records
`operator_shortcut` with `via: "direct"`. Module-opened routes do not get that
shortcut. With `routine_actions: "prompt"`, none of these routes uses the
shortcut. `presence.request` is unchanged.

With `dangerous_from_terminal: "refuse"`, an undeclared operation on a Direct
or module-opened route is refused without a prompt. For a summary-only
request the code is `operator_presence_unavailable` with
`detail.reason: "app_only"`. An absent or unknown `kind`, an
absent operation name or a name outside `confirm_operations` counts as
undeclared. `kind: "enrollment"` never takes a shortcut, so under `refuse` it
is refused on these routes too.

Summary-only refusals:

| Code | Meaning |
| --- | --- |
| `operator_declined` | Declined or withdrawn. `detail.reason`: `person`, `not_authenticated` (Linux: the question ended without the right password, and polkit didn't say that the person closed it; this isn't a "no" and starts no cooldown), `backoff`, `route_closed`, `module_closed`, `caller_cancelled`. A module `backoff` refusal also includes `detail.retry_after_ms`, the rounded-up milliseconds until its 30-second `(module, principal)` cooldown ends; older daemons may omit it. |
| `operator_presence_unavailable` | The prompt could not be shown or completed, or the operation requires an app route. `detail.reason`: `no_presence`, `timeout`, `module_limit`, `queue_full`, `queue_wait`, `provider_stuck`, `operator_prompt_setup_required` (Linux: `ck setup operator-prompt` must run once), `root_user` (Linux: the daemon runs as root), `account_without_password` (the account has no password; [see below](#account-without-password)), `unsupported_platform`, `provider_error`, `app_only`. No reason confirms anything: a command must not replace the check with a question of its own. |
| `operator_summary_invalid` | The summary breaks the daemon's summary rules. |
| `operator_request_not_permitted` | The asking connection is not a nonce-proven module serving an open route with a verified opener. |

If the "Verify it's you" prompt on this computer is declined, or ends with a wrong
password, within 1.2 seconds,
it is shown once more, because the key was probably meant for another window; the
second answer counts. The time limit covers both prompts together.

**Where Linux asks.** The question belongs to the program that opened the route, if
that is a client on this computer and not a module. It then appears where that
program runs: in the desktop's window, or in the terminal of a command over SSH. The
daemon proves which process it is before it asks. Without such a program, or if it
can't be proven, the daemon asks for itself, which reaches a desktop's window and
never a terminal. If the program's own session can't ask, the daemon's window is
tried once as well. So the same request can be answered on a desktop and refused with
`no_presence` on a server. A command that wants to be asked in its terminal follows
[module-surface.md](module-surface.md#verify-its-you-in-a-commands-terminal).

<a id="account-without-password"></a>
**An account without a password.** `account_without_password` means that nobody could
confirm it with a password, because this account has none. It isn't a decline and
starts no cooldown. The person has to set a password first; show that, and don't ask
again by yourself. On Linux the daemon looks before it asks and shows no prompt. It
goes with the state `password_missing` of
[`server.describe.operator_prompt`](#can-the-person-confirm-here). It reads that state
again before every such refusal, so the next question works as soon as there is a
password. If the state can't be read, it asks. On Windows without Windows Hello the
reason comes after the prompt: the person typed nothing, and Windows answered that an
account without a password can't sign in this way. macOS never sends it. While a
paired device can still answer an any-device question, the daemon waits for that answer.
For an approval of settings, the code is `approval_surface_unavailable`. `detail.reason`
names the reason there, too, when the person can do something about it: this one,
`operator_prompt_setup_required`, `root_user`, `no_presence` and `provider_stuck`.

The prompt implementation is `crates/subc-daemon/src/operator_confirm.rs` and
the operating-system prompts are in `crates/subc-presence`.

#### Asking only at this computer

Some confirmations must come from a person at this computer, for example when
the module then signs with a key of this computer. Such a request has the
optional member `answer_at`:

```json
{"op":"operator.confirm","summary":"Unlock the approval key","route_channel":3,"route_epoch":1,"answer_at":"this_computer"}
```

`"this_computer"` is the only value. With it:

- Only this computer's own prompt can answer: Touch ID or the password on macOS,
  Windows Hello or the password on Windows, polkit or the password in a terminal
  on Linux. No paired phone or paired desktop is asked, and no answer from one
  is taken, also when a paired device opened the route.
- No confirmation shortcut applies. The person is asked even for an operation in
  `confirm_operations` or `routine_operations`, from every route and under every
  `routine_actions` setting.
- If this computer can't ask, the refusal is the usual
  `operator_presence_unavailable` with its reason. `dangerous_from_terminal:
  "refuse"` applies as without the member.

The reply then has two more members:

```json
{"op":"operator.confirm","outcome":"confirmed","answered_at":"this_computer","interactive":true}
```

`interactive` is `true` only when the operating system reported that a person
confirmed in a prompt that this computer showed. It is `false` when the yes came
from anything else, for example the test setting that approves without a prompt,
and whenever the service can't tell. A yes that a polkit rule gives without asking
is still refused with `provider_error`, as for every `operator.confirm`. A module
that needs a person must check both members, not only `outcome`.

The service refuses any other value of `answer_at`, `null` included, with
`invalid_control_body` before it asks anybody. It does the same when the request
also has `review`, because a review has its own rules about where it is
answered. It never asks in more places instead.

Send `answer_at` only when the current connection's
`HELLO_ACK.subc_capabilities` lists `operator-confirm-answer-at/v1`. Check again
after a reconnect. An older service may ignore the member and ask everywhere; its
reply has neither `answered_at` nor `interactive`, so never read a reply without
them as the yes of a person at this computer. Requests without `answer_at`, and
their replies, are unchanged.

The audit line `operator_confirm_audit` of such a request has
`answer_at="this_computer"` and `interactive`, which is `false` for every refusal.

In Rust, `ModuleHandle::confirm_at_this_computer` checks the capability, sends the
request and returns both members. The recorded samples are in
[`vectors/operator-confirm-answer-at-v1`](../vectors/operator-confirm-answer-at-v1/README.md).

#### Words for the system window

If the current connection advertises `operator-confirm-words/v1` in
`HELLO_ACK.subc_capabilities`, a module may send `words` beside the required
English `summary`. `words` is a phrase object as defined by `cortexkit-causes`,
using a phrase listed as `system_reason` for the asking module. Its `module`
may be omitted; if supplied, it must name the asking module.

The service reads the English system reason and compares it to `summary`
byte for byte, even on Windows and Linux. If they agree, macOS can show the
reason in its sentence, and Windows and polkit can show the standalone question.
Only English is enabled now. A missing, invalid, unknown, mismatched, or
unusable phrase keeps the normal English prompt; it never refuses an approval
request. With question details on, the local prompt stays as it was. `summary`
still supplies the audit and shortcut rules. Words do not change who can answer
or what a yes means.

On `presence.request`, `words` can accompany `summary` on both targeted and
any-device requests, with or without a full review. The verified relay must
advertise `presence-request-words/v1` in `capabilities.provides`, in addition to
the presence capabilities the request already needs. The service supplies the
phrase owner (`subc` or the asking module's registered ID) and omits the member
if its JSON value exceeds 4,096 bytes. The paired review and its digest do not
include `words` and do not change. See the
[relay samples](../vectors/operator-confirm-words-v1/README.md).

In Rust, a module asks with `ModuleHandle::ask_operator` and
`OperatorQuestion::words`, or with `confirm_operator_review_in_words`. In
TypeScript, `confirmOperator` and `confirmOperatorReview` take `words` as their
last argument. Both leave the phrase out when the service doesn't read it.

#### Operator review

A module can attach the full list of changes for the person to review:

```json
{
  "op":"operator.confirm", "route_channel":3, "route_epoch":1,
  "summary":"Enable calendar access",
  "review":{
    "format":"operator-review/v1", "title":"Enable calendar access",
    "sections":[{"heading":"Allow reading", "entries":[{"label":"Calendar", "detail":"Work"}]}]
  }
}
```

Send `review` only when the current connection's `HELLO_ACK.subc_ops` lists
`operator.confirm.review/v1`. Check again on reconnect: an older daemon can
silently ignore `review` and run the summary path. Never retry a review as a
summary-only confirmation. On a supporting daemon, the presence of the member,
even if `null` or malformed, selects the review path. A review never takes a
shortcut, even for an operation in `confirm_operations`, and an OS prompt
alone cannot confirm it. Omitting `review` leaves summary-only behavior
unchanged.

**Daemon-authored reviews.** The daemon uses the same canonical and delivery
formats when it asks for its own privileged operation or module-control grant.
Only these reviews carry the display name `CortexKit` in `asked_by`. The title
names the operation, and the entries identify its target and the path of the
requesting program when known ([What a question shows](#what-a-question-shows)).
`opened_by` and the entry about the requester name the computer as
`computer_name` does ("a program on <computer name>"), never "this computer":
the desktop app and paired devices show the same bytes. A grant also names its scope and lifetime.
The requested operation still receives its regular control response, not an
`operator.confirm` reply. With no eligible review surface, the regular local
OS prompt can still answer a daemon-authored review; it cannot substitute for
a review submitted by a module.

A module display name that folds to `CortexKit` (compatibility forms, case,
whitespace and letter look-alikes) is displayed by module ID instead, both
in prompts and reviews and in the catalog. If the ID also folds to `CortexKit`,
the display says `a module`. Structured module IDs do not change.

**Validation.** The daemon stops at the first failure, in this order:

1. Permission and route checks: `operator_request_not_permitted` or
   `dangerous_from_terminal`.
2. The JSON shape of `review`: a missing required field, `null` or a wrong
   JSON type gives `type_invalid`; an unknown member gives `unknown_member`.
3. `review.format` must be `operator-review/v1` (`format`).
4. The existing summary rules apply (`operator_summary_invalid`).
5. `summary` must exactly equal `review.title` (`summary_mismatch`).
6. There must be 1–64 sections (`no_sections`, `too_many_sections`). Each
   section may have 0–1,000 entries, with at most 4,096 entries in total
   (`too_many_entries`).
7. Check each string in document order. The title and headings must have
   1–200 Unicode scalar values; labels and `detail` must have 1–1,024 UTF-8
   bytes. Text must be printable and single-line, with no control or bidi
   formatting characters, U+2028, U+2029 or leading or trailing whitespace.
   `detail` may be omitted, but an empty string is invalid. The reasons are
   `text_invalid` and `text_too_long`.
8. Apply `backoff` and admission limits. A review counts as one pending
   confirmation for `module_limit` and `queue_full`. `queue_wait` does not
   apply; a stuck or unavailable OS provider does not cause an admission
   refusal.
9. The canonical review, including the header, must fit in 65,536 bytes
   (`too_large`). Nothing is shortened.

The shape, format, title match, count, text and size failures use
`operator_review_invalid` with the listed `detail.reason`. Its `detail.path`
is structural, rooted at `review`, with dots and zero-based indexes, such as
`review.sections[2].entries[7].label`. For `unknown_member` it points to the
containing object, never the submitted key. A size failure points to `review`.

**Binding.** At admission the daemon freezes a fresh opaque `request_id`
(16 random bytes in lowercase hex), an absolute wall-clock `expires_at_ms`
and a monotonic deadline (a 290-second window). The canonical review is the
UTF-8 RFC 8785 serialization of an object with
`"format":"operator-review-canonical/v1"`, `computer_name`, `asked_by`,
`opened_by`, `request_id`, `expires_at_ms`, `summary` and `review`. The daemon
supplies the names of this computer, the asking module and the route opener.
`review_digest` is the canonical bytes' SHA-256 digest (64 lowercase hex
digits, no prefix). The check code is the first six digest digits uppercased
and grouped as `XXX-XXX`. The binding does not change on redelivery.

The canonical bytes travel as unpadded base64url, in `canonical` on a Desktop
watch and `review` in `presence.request`, beside `review_digest`. Before
showing the review or signing an approval, a receiver decodes the bytes,
verifies the digest, parses the canonical body strictly and checks that its
`request_id`, `expires_at_ms` and `summary` match the carrying frame. A mismatch
must not be shown or signed.

**Delivery and outcome.** A local route can use [Desktop watches](#desktop-review-watch-and-answer)
and [any-device presence](#review-on-a-local-route). A paired device's route
uses [only that device](#review-on-a-paired-devices-route). If no Desktop watch
was open at admission and Connected Devices was not asked or answers
`unavailable`, the review ends as `unavailable`. The same applies if the last
live leg fails before any Desktop watch received the review. Once a watch
has received it, a failed paired leg or closed watch does not end the review;
a new watch can see it again until a decision, expiry or withdrawal.

Only one transition out of `open` can decide the review. A decision needs the
original route binding still live, both deadlines still ahead, and a current
attempt matching the request ID and digest. A successful decision sends a
`RESPONSE` on the module's original correlation:

```json
{"op":"operator.confirm","outcome":"confirmed","request_id":"<request ID>","review_digest":"<digest>","answered_on":"desktop"}
```

`answered_on` is `desktop`, `paired_device` (any-device) or `this_device`
(the device whose route it was). The last two also include `device`, the
answering fingerprint. A module must reject a review confirmation missing
`request_id` or `review_digest`. There is at most one reply; no reply arrives
if the route dies before it can be delivered. A lost reply is not proof of
success.

Review refusals are ERROR frames and carry no confirmation binding fields:

| Code | `detail.reason` or meaning |
| --- | --- |
| `operator_request_not_permitted`, `dangerous_from_terminal` | Permission or route policy refused the review. |
| `operator_summary_invalid` | The summary is invalid. |
| `operator_review_invalid` | `type_invalid`, `unknown_member`, `format`, `summary_mismatch`, `no_sections`, `too_many_sections`, `too_many_entries`, `text_invalid`, `text_too_long`, `too_large`. |
| `operator_presence_unavailable` | `module_limit` or `queue_full` at admission, `review_unsupported` if no eligible surface can show the review, or `timeout` when either deadline expires. |
| `operator_declined` | `person` for an explicit decline, `backoff` with `detail.retry_after_ms` during the cooldown, or `route_closed`, `module_closed`, `caller_cancelled` for withdrawal. |

`busy`, `check_failed` and `local_unavailable` are Desktop answer outcomes,
not module refusals.

**Readiness.** `operator.review_ready` is a module request advertised in
`HELLO_ACK.subc_ops`. It takes no fields beyond `op`:

```json
{"op":"operator.review_ready"}
{"op":"operator.review_ready","desktop":true,"paired_devices":false}
```

`desktop` means a Desktop watch with a current mark is open now.
`paired_devices` means Connected Devices is ready and advertises both
`presence-request-review/v1` and `presence-request-any/v1`. These flags are
hints, not a promise of per-device eligibility or delivery.

**Privacy and ledger.** A request with `review` is sensitive before validation.
The daemon never writes its summary, review, raw frame or prompt text to logs,
ledger records or errors. Canonical bytes are kept only while the review is
open, including any copies held by delivery or prompt tasks. Pre-admission
refusals write no review ledger record. An admitted review's terminal activity
entry (`operator_confirm_outcome`) has these `details` keys:

| Key | Value |
| --- | --- |
| `request_id`, `review_digest` | The frozen review binding. |
| `asked_by` | Asking module ID, not its display name, or `CortexKit` for a daemon-authored review. |
| `outcome` | `approved`, `declined`, `expired`, `withdrawn` or `unavailable`. |
| `sections`, `entries` | Counts, not text. |
| `answered_on` | The deciding surface, only for `approved` or `declined`. For a daemon-authored review: `local_prompt`, `desktop` or `paired_device`. |
| `device` | The answering fingerprint, only for `approved` or `declined` on a paired device. |

See the [operator-review wire vectors](../vectors/operator-review-v1/README.md)
for reproducible canonical bytes, digests and complete sample exchanges.

### 5.2 `config.fleet_deliver`

Only the current, launch-verified process of the reserved module `callosum`
(principal `reserved:callosum`, the fleet's device key registry) may send this;
any other caller is refused `fleet_caller_not_permitted`. The body:

```json
{"op":"config.fleet_deliver","fleet_id":"…",
 "devices":[{"fingerprint":"…","form":"p256","key_b64url":"…","registered_at_ms":0,"removed_after_ms":1}],
 "records":[{"container_b64url":"…","payload_b64url":"…"}]}
```

`devices` is the registry's key book for this computer, including removed keys
with their latest removal time (`removed_after_ms`, omitted when never
removed). Each row's `fingerprint` must be the lowercase SHA-256 of its key
bytes, `form` must match them (`p256`: 65-byte uncompressed SEC1; `rsa`:
294-byte DER), and no fingerprint may repeat; otherwise the whole call is refused
`invalid_control_body`. `fleet_id` must be 1 to 128 printable ASCII characters
without spaces, even when `records` is empty. At most 64 records. By
convention the registry sends them in record-id order; the daemon doesn't depend
on the order and doesn't check it. A container may leave out its value (the record's detached payload) or
carry exactly the delivered one, of at most 64 KiB. A container may be at most
8 KiB as delivered (base64url), so a value carried inline must be small.

One device signature can cover up to 64 records: each container then carries
the whole ascending list of their digests as `digests`. The daemon checks each
such record by itself, so one that is refused doesn't hold up the others. A
container with a full list fits the 8 KiB only with its value detached.
Daemons before 0.75.2 refuse `digests`.

The daemon verifies each record itself with the fleet record format
(`cortexkit-fleet-records`): kind, fleet id, the device signature against
`devices` only (never a computer key), issue time, and the payload digest. It
then checks the record on its own: its module's schema marks the pointer, and a
`set` value merged over the setting's defaults is valid for the setting. This
computer's own settings are never consulted; see the one-unit rule in section 2.

Per subject the daemon keeps the newest record that passes, among the record it
holds, its pending record and the records newer than the held one (at equal
generations the greater id is newer). A record older than the held one never
replaces it. When nothing passes, the newest record is kept as `refused`, so an
older record can't take its place. A newer record that fails is answered
`refused` and the value held before stays; the record is kept as the subject's
pending record (one per subject; a newer one replaces it), so a later check can
take it once it passes and a plan chains past it. When the module isn't
installed, hasn't declared its settings, or its settings can't be read,
nothing can be checked: a held value that applies stays as it is and a newer
record is answered `waiting` (`guard_unavailable`) and kept as pending;
otherwise the newest record is kept as `waiting`. Waiting and pending records
are checked when the module declares its settings, once an approval approves
its declaration, and at every delivery. A check that finds the store or a
declaration moving (`config_busy`) is tried again up to four times, waiting
longer each time. A record may be at most 2^32 generations past the held one for
its subject (or past 0). A held record that applies is not verified again, only
checked, so a later signer removal does not undo a value that applied, but a
schema that no longer accepts it stops it applying.

A held record that doesn't apply (a `waiting` or `refused` row, or a pending
record) is promoted only after it is verified again against the newest device
keys: every delivery verifies it with the delivered `devices`, and one whose
device was removed (`signer_removed`) is dropped, leaving a tombstone, and
answered `signer_removed` if it is delivered again. One that fails for another
reason (its device isn't listed, or was removed before the record was issued)
is kept but not promoted; a pending record in that state shows `waiting` with
`signer_unknown`. The verdict is kept with the record, and anything the row
limits put back carries this delivery's verdict. Only a record whose own
signer was removed is buried. When a row is dropped because its signer was
removed and the pending record behind it can't be promoted (its own signer is
only left out), that pending record leaves the rows without a tombstone, so it
can be delivered again once its signer is listed. If it was delivered again in
that same call, it gets no answer. A check without a
delivery (at declare, or after an approval) has no device keys; it promotes
only a record the last delivery verified, so a device that delivery removed
or left out keeps the record from applying.

Setting records never expire. So when the daemon drops a record (a row evicted
to make room, dropped by a fleet switch or because its module may take no fleet
settings, a pending record dropped to make room, or a record whose own device was
removed, including a held row dropped for that reason),
it keeps a tombstone with the fleet id and the highest generation and id it
held, and answers a record of that fleet and subject at or below it
`superseded`; a plan chains past it. Tombstones are kept only for the current
fleet and the one before it, so switching back and forth between many fleets
doesn't pile them up; returning to a fleet two or more switches back finds no
tombstones for it. They take at most 512 KiB, which is about 1,900 to 3,800
tombstones depending on the fleet id's length (the 4096-entry limit never binds
first), dropping the oldest first; the 8 MiB row limit leaves room for them.
Two full fleets can need more than that (a switch away from a fleet of 1024
subjects buries every row), so even the previous fleet's tombstones can be cut
short. Once a subject's tombstone is dropped, a record older than the one it
named is taken as new again, as is every record after a store recovery:
leaving recovery starts a new store with no rows or tombstones, so every record
the registry
delivers is checked as new (an older one, if the registry still sends it, can
apply until the newest arrives).

The daemon holds at most 1024 subjects and 8 MiB of rows per fleet, counting
each row by an upper bound of its encoded size, and at most 128 subjects per
module, on every path that writes rows. While the byte limit is broken it
first drops pending records this call added (each leaving a tombstone). Then,
while any limit is broken, it turns away records of this call whose value
doesn't apply; then, for a record whose value applies, it drops the oldest held
rows that don't apply and that the delivery doesn't name (`waiting` rows of
modules unknown here, then `refused` rows, then clears), and only then turns
that record away. Rows stored before
these limits are trimmed, oldest first, the next time rows are written.
Subjects of the daemon's own settings and of `callosum`, the registry of the keys
that prove the records, are never held. When `fleet_id` differs from the held
fleet, the earlier fleet's values stop applying, and the daemon logs the
switch.

The reply is `{"op":"config.fleet_deliver","results":[{"record_id","state","reason"?}]}`
in request order. A record whose id cannot be read is left out, which means
not answered. States and reasons:

| `state` | `reason` | Meaning |
| --- | --- | --- |
| `applied` | | The value (or clear) applies. |
| `applied_overridden` | | Kept, but this computer's user settings set something inside the setting, so they are used instead. |
| `waiting` | `signer_unknown` | No listed device key matches the signer. |
| `waiting` | `guard_unavailable` | The module isn't installed, hasn't declared its settings yet, or its settings can't be read right now; the record is kept and checked later. When a value already applies for the subject, that value stays and the record waits as pending. Also: a project settings write planned against the subject's record is still running; the subject stays exactly as it is and this record isn't kept, so the registry delivers it again. |
| `refused` | a record format code, such as `signer_removed`, `signature_invalid`, `payload_digest_mismatch` | Verification failed. |
| `refused` | `not_fleet_setting` | The schema doesn't mark the pointer, or the subject names the daemon's own settings or those of `callosum`. |
| `refused` | `value_invalid` | The payload isn't `{"set": …}` or `{"clear": true}`, or the value merged over the setting's defaults isn't valid for the setting. A value that applied before stays, and a newer record waits as pending. |
| `refused` | `payload_too_large` | The detached value is larger than 64 KiB. Not held. |
| `refused` | `record_too_large` | The container is larger than 8 KiB as delivered. Not held. |
| `refused` | `fleet_rows_full` | This computer holds 1024 subjects or 8 MiB of rows for the fleet, or 128 subjects for the module, and the record's value wouldn't apply or nothing could be dropped to make room. Not held; a value that applied before stays. |
| `refused` | `generation_out_of_range` | The generation is more than 2^32 past the held record's (or past 0). Not held. |
| `superseded` | | A newer generation holds the subject, or the record is at or below the tombstone of a dropped row. |
| `superseded` | `generation_conflict` | Another record of the same generation won. |

Whole-call refusals (nothing changes): `invalid_control_body`,
`config_gate_inactive`, `config_gated` (the store is in recovery),
`config_unavailable` (this computer has no machine id, the daemon
configuration can't be read, a module's views can't take its new fleet values,
or the fleet's share of the store is full), `config_busy` (on an unstamped
install the store or a declaration changed twice while the call read the
modules, or the delivery switches fleets while a project settings write planned
against one of the held records is still running; retry). A module whose settings can't be read keeps
its held rows as they are rather than failing the call. Holding any fleet
record or tombstone raises the store's minimum daemon version to 0.66.0.

### Keys that may approve

The service keeps the list of the keys that may approve on this computer in its own settings record, and it checks the signature under a yes itself. On Windows, Linux and unsigned builds, that record uses digest-only integrity, so the list does not protect against a program that can write the same user's files. The service accepts approver requests only from the Connected Devices that it started; any other connection gets `approver_sender_not_allowed`.

A service configured with a settings store names `approver.take_over` among the operations of its hello answer. Connected Devices sends these operations, the member `proof`, and the members `approver_pairing` and `approver_key` of `operator.confirm` only then. An older service refuses a review's answer with a member that it doesn't know. Connected Devices names `approver.keys/v1` in its hello's `control_ops` as soon as each yes carries a proof.

The bodies are `subc_protocol::approver`; samples are in [`vectors/approver-v1`](../vectors/approver-v1/README.md).

**`approver.take_over {computer, devices}`** comes first on every registration. `computer` is this computer's static public key, `devices` every approval key that Connected Devices has: `{kind, alg, public_key, device_key?, pairing_id?, name?}`. `pairing_id` is opaque text of Connected Devices' own, 1 to 128 bytes without control characters. The second key of a phone, for a tap, is never one of them.

- The first take-over request for a settings record is accepted with the supplied keys, and the answer is `taken`. The record remembers that. Every later request is answered with `already_taken`, and the service doesn't look at its `devices`: the store of Connected Devices is a file that other programs of the same user can write.
- An empty list counts. If Connected Devices can't read its keys, it sends nothing.
- Both answers name the keys of the service's list with their state, `removed: true` beside `waits` for a key that a person [took off the list](#approval-list-for-the-owner) (since 0.25.66), and in `open_devices` the devices whose first key the service still awaits. Connected Devices sends an `approver.end` for each key or device in them that no longer exists there.
- `notice {id, names}` stands in every answer until `approver.announced {id}`. Connected Devices shows it once: "Phone and Studio can approve settings on this computer."

**`approver.offer {device, added_by?}`** comes while a device registers its key: over its own link, over the link of the computer that vouches for it, or when the Alfonso app on this computer registers its own key. It never comes for a key that was only read from a file. The answer is `taken`, or `waits`: the key is noted, and it can't approve until a person has said yes to it. The service saves its name for that question, without control characters and up to 128 bytes. A `vault` key stays waiting, never starts a question and never counts as a verified approval. Any other key is `taken` at once in these cases:

- The person confirmed this device's pairing within the last 24 hours, and it is the device's first key. `operator.confirm` names the device in `approver_pairing {device_key, may_add?}`; the yes opens a place for one key, and the key closes it.
- The person confirmed exactly this key of Alfonso on this computer within the last ten minutes. `operator.confirm` names its fingerprint in `approver_key`.
- The device that adds this computer with a code got a place for its first key ([`approver.place`](#a-place-for-the-device-that-adds-this-computer)). The place is the same as after a confirmed pairing.
- `added_by` names a computer whose place lets it bring an app, and the key has the kind `paired_desktop` ([below](#a-place-for-the-device-that-adds-this-computer)). A key that waits already is taken, too, when it is offered this way.
- The list has the key already as taken. The offer changes nothing then, with one exception below.

A key can only lose by a change of its kind. If the list has it as `local` and it is offered as `vault`, it becomes a `vault` key and waits, without a question. If the list has it as `vault` and it is offered as `local`, it stays a `vault` key. A take-over can name a key `local` that the vault holds, because an older Connected Devices didn't record the difference; its next registration corrects that.

Only Connected Devices can include `approver_pairing`, `approver_key` or [`approver_list`](#one-yes-for-a-new-identity-and-its-list) in `operator.confirm`, only one of them, and only on an ordinary question, not together with `review`. An invalid combination is refused as `invalid_control_body` before anybody is asked.

**`approver.end {what}`** with `{"device_key": …}` removes all keys of a device and its open places, with `{"key": …}` one key. The answer says how many keys went. It needs no question, because it only takes authority away.

**`approver.read {}`** returns `{revision, keys, open_devices}` after the service has answered a take-over on this registration. The two lists have the same types and order as in that reply. The read changes nothing and starts no question. Compare the opaque `revision` only for equality: it differs when either list differs and can be equal after a restart. This operation is available when it appears in the service's hello answer.

**`approver.changed {revision}`** is a best-effort channel-0 PUSH to Connected Devices if it names `approver.changed/v1` in its hello's `control_ops`, as with `approver.keys/v1`. It is no manifest capability: `capabilities.provides` refuses a name with a dot. The service sends it when an answer to a waiting key's question, a confirmed pairing, `approver.place` or starting the list anew changes either list. Other approver requests from that connection get their own replies instead. The push contains only the revision, and is not retried. An open pairing place that expires sends no notice. Read after take-over at the next registration, or at any time after take-over, to recover from a missed notice or see expired places.

Errors: `approver_key_invalid` (the bytes don't fit `alg`, or a member is missing or has another form), `approver_computer_changed` (the list belongs to another static key; nothing changed), `approver_not_confirmed` (an `approver.place` that no new computer and no person allows), `approver_take_over_first` (an offer, place, end or read before a take-over was answered on this registration), `approver_list_full` (64 keys), and `approver_store_unavailable` (the settings record can't be read or written now; retry the request at the next registration).

**A new computer identity.** Connected Devices creates a new identity when it starts without one, for example on a fresh setup or after a restore without its secrets. A trust import or exact copy keeps the identity. After `approver_computer_changed` the service asks once per registration, only on this computer, whether to start the list anew. Only an interactive yes changes it. The service then saves an empty list for the new identity and restarts Connected Devices so it registers again. Its next `approver.take_over` gets `already_taken` with the empty list; it doesn't take over the keys in that request. The devices must offer their keys as they register, and the keys wait. A no or no answer leaves the old list as it is. There are two ways around that question of the service: the person has said yes already, in Connected Devices' own question ([below](#one-yes-for-a-new-identity-and-its-list)), or says it in a terminal, for example on a server without a screen ([`approver.start_anew`](#approval-list-for-the-owner)).

**The proof.** The answer to a settings card, to `presence.request` and `presence.review_answer` carry `proof {statement, signature, key}` beside a yes. `statement` is the exact bytes that the device signed, `key` the SHA-256 of the registered key's bytes. `cortexkit-approval-statement` says what a statement holds. The service takes the public key from its own list, never from the answer, and computes every digest from its own text. A no carries no proof.

From core 0.25.61, if Connected Devices names `approver.keys/v1`, a device's yes counts only if its proof fits, including for a `local` key. For an older Connected Devices the service keeps the old behavior and logs that it did not require a fitting proof. A no needs no proof. A refused yes is not a no. The service logs its judgement and reports a cause where the asker gets one: `approval_key_unknown`, `approval_key_waits`, or `approval_proof_invalid`. On a presence request, `any_device`, or a review, a refused yes is as if the device did not answer; this computer's question goes on. The service does not send another paired request for that question.

**A waiting key.** When a proof fits in every other way for an open card or request, the service asks whether that device may approve on this computer. It asks on this computer and sends the question only to paired devices with a taken key, never to the waiting device. Only an interactive yes here or a yes with a fitting proof from one of those devices counts. There is one question per key and at most one of these questions open at a time. A yes saves the key as taken. A no takes it off the list, also if a place has taken the key while the question was open; the same key cannot lead to another question until its device offers it again or the owner wants to allow it. Either change sends `approver.changed` to Connected Devices if it opted in. Without an answer the key keeps waiting. A service restart discards open questions and held answers, not the saved list.

The service holds a settings card's yes while it asks about the key. Several open cards that receive a yes from the same waiting key share the question. After the person allows the key, the service checks the original yes again. It counts only if the card is still open and unexpired and the same key entry and pairing are still in the list. If the person does not allow the key, the still-current card can be filed again for the other devices. Presence and review answers from waiting keys are not held. The key question waits for its turn, and after the key is taken the device's next fitting yes counts.

When a list exists, `config.status` (also `ck config status --json`) includes `"approvers": {"taken": 2, "waiting": 1}` in `status`. An empty list reports both counts as zero. `ck config status` points to `ck config approvers` when devices are waiting. The service records changes to the list in its confirmation audit, with the change, kind and first eight fingerprint characters, never key bytes or device names. An opened place is recorded with the first eight characters of the device's static key. After undoing an update to a service that doesn't know the list, that service drops the list on its next settings-store write; updating again then takes the keys over and shows a new notice.

#### One yes for a new identity and its list

When a person gives this computer a new identity in Connected Devices, one question is enough. Its `operator.confirm` has the optional member `approver_list`:

```json
{"op":"operator.confirm","summary":"Give this computer a new identity in Connected Devices? Every pairing on it ends.","route_channel":4,"route_epoch":2,"approver_list":"start_anew"}
```

The other value, `"place_adder"`, is for [adding this computer with a code](#a-place-for-the-device-that-adds-this-computer). Send `"start_anew"` only when the current connection's `HELLO_ACK.subc_capabilities` lists `approver-list-start-anew/v1`; an older service ignores the member and asks its own question later. Any other value, `null` included, another sender, or the member together with `review`, `approver_pairing` or `approver_key` is refused as `invalid_control_body` before anybody is asked.

- The service adds a sentence of its own to the question: "Your devices can't approve here until you allow them again." The summary's limit of 200 characters holds for both together, with a space and, if the summary ends without one, a full stop between them. If they don't fit, the refusal is `operator_summary_invalid`. The audit records both. With [`words`](#words-for-the-system-window), the sentence follows the module's phrase and has the code `note_approvers_start_anew` in the service's list; `words` and `summary` must agree without it.
- The question is asked and answered as with [`answer_at: "this_computer"`](#asking-only-at-this-computer), also when the member `answer_at` is missing. No paired device is asked, no shortcut applies, and the reply has `answered_at` and `interactive`. A yes that no person gave in a prompt is refused as `operator_presence_unavailable` with the reason `no_presence`.
- The service remembers the yes in memory only: for ten minutes, for one use, and for the identity that the list belongs to at that moment. The time runs on while the computer sleeps. A restart of the service forgets the yes. The yes alone changes nothing.
- If the next `approver.take_over` from Connected Devices names another `computer`, the service starts the list anew in the same step and answers `already_taken` with the empty list. Nobody is asked, and Connected Devices isn't restarted. The change is audited like one after the service's own question and sends `approver.changed`. If the list can't be saved, the refusal is `approver_store_unavailable` and the yes stays usable until its time is over.
- Without such a yes, the request is refused with `approver_computer_changed`, and the service asks [by itself](#keys-that-may-approve).

The request is in [`vectors/approver-v1`](../vectors/approver-v1/README.md). The exchange, the refusals and the words of the question are in [`vectors/operator-confirm-answer-at-v1`](../vectors/operator-confirm-answer-at-v1/README.md).

#### A place for the device that adds this computer

A person adds a computer with a code from a computer or phone that they already use. That device may afterwards also approve what the new computer asks for. When the code is shown, nobody knows yet which device will use it, so no question can name it. `approver.place` names it afterwards.

**`approver.place {device_key, may_add?}`** opens the same place as a confirmed `approver_pairing`: for the first key of this device, for 24 hours. The answer is the same request again. Connected Devices sends it only to a service that lists it in its hello answer. The sender rules are those of `approver.offer`. Connected Devices can't give a device authority by itself, so the service opens a place only in one of two cases:

- **A new computer.** The list began without any key in the first `approver.take_over`, at most 24 hours ago. No key in it could ever approve, no person took one away, and no place was ever opened. A key that only waits changes nothing about that. The first of these ends the case for good, also if `approver.end` removes the key again. A list that was started anew is never a new computer's: the person was told that nobody can approve until they allow it again.
- **A person's yes at this computer,** described below. It is used up by the first place, whichever device gets it.

Otherwise the refusal is `approver_not_confirmed` and nothing changes. A `device_key` or `may_add` of another form is `approver_key_invalid`.

The key can come before the place. If the device's only key waits, it is taken at once. If the device has a key that is taken or that a person took off the list, or if several of its keys wait, nothing changes and the yes stays usable. The place, the key and the audit belong to one change of the settings record: if it can't be saved, the refusal is `approver_store_unavailable`, and the yes stays usable, too. A place sends `approver.changed`.

The record remembers a new computer with a mark that only a first take-over without keys sets. A service that doesn't know the mark drops it when it writes the record. The computer then no longer counts as new, and a place needs a person's yes.

**The question** before Connected Devices shows a code carries `approver_list: "place_adder"`:

```json
{"op":"operator.confirm","summary":"Show a code to add this computer?","route_channel":4,"route_epoch":2,"approver_list":"place_adder"}
```

Send it only when the current connection's `HELLO_ACK.subc_capabilities` lists `approver-list-place-adder/v1`. An older service refuses the value or ignores the member. The rules are those of [`"start_anew"`](#one-yes-for-a-new-identity-and-its-list): who may send it, what it can't be combined with, that it is asked and answered only at this computer, that only a yes from a person in a prompt counts, and that the service remembers it in memory only, for one use and for the identity that the list belongs to at that moment. There are three differences:

- The service adds the sentence "Whoever adds it with this code can then also approve what this computer asks for." Its code is `note_approvers_place_adder`.
- The yes counts for 30 minutes. Starting the list anew ends it earlier.
- It allows one `approver.place`.

**An app on the device that adds.** If `may_add` of a place or of a confirmed pairing has `"app"`, that computer can also bring one app: within 24 hours of the confirmation, the service takes one key of the kind `paired_desktop` whose offer names the computer's static key in `added_by`. The app has a static key and a pairing of its own. It doesn't matter whether the computer's own key has come. Ending the computer with `approver.end {"device_key": …}` or taking its key off the list closes this place. The app's key stays, because it belongs to the app's pairing. An app that a person took off the list can't come back this way: its key waits. An older service ignores `added_by`, and the key waits there. For a pairing that an older service confirmed, this place isn't open.

The bodies are in [`vectors/approver-v1`](../vectors/approver-v1/README.md), the question in [`vectors/operator-confirm-answer-at-v1`](../vectors/operator-confirm-answer-at-v1/README.md).

#### Approval list for the owner

`server.describe` advertises `approver.list`, `approver.decide` and `approver.start_anew` when the service has a settings store. They use channel 0 on the owner's direct local socket or named pipe. This is how `ck` and the desktop app connect. The service does not distinguish between programs run by the same owner. Module connections, claimed connections, scoped routes and network connections cannot use these operations.

**`approver.list {}`** replies with `{op, revision, keys: [{id, device: {id, name?, kind?}, state, this_computer?, since_ms?, last_used_ms?}]}`. It asks no questions. `keys` is empty if no devices are listed, including before take-over. A row's `id` is the fingerprint of its key: SHA-256 of the public key in 64 hex digits, the same that Connected Devices reports. An app finds its own row by it, because one computer can have several, one for each app that approves. It goes back in `approver.decide`. `device.id` identifies the device, which may have more than one entry. Neither ID contains key bytes. From Connected Devices the list gets the names and kinds recorded with offers and take-over. There is no `name` when it is unknown. `state` is an open string: `taken` means the device may approve, `waiting` that it still needs permission, and `removed` (since 0.25.66) that a person took it off or refused it. `this_computer: true` marks an entry the desktop app uses to sign approvals given here; it is absent otherwise.

Times are milliseconds since the Unix epoch, omitted when unknown. `since_ms` tells when a taken entry began to count, when a waiting entry was first recorded, or when a removed one was taken off. An existing approval by question can have a recorded offer time but no recorded approval time. The service does not report `last_used_ms` because it does not keep a last-used time for every entry. Older services can read records written with the optional approval time. If they rewrite the record, only that time is lost.

**`approver.decide {id, allow, revision}`** replies with the current list in the same shape, with `op: "approver.decide"`. Use the entry ID and opaque revision from one list. `allow: true` for a waiting or removed device uses the same question as a waiting proof, including for a waiting key of this computer. On Linux it can ask in the caller's terminal if the caller has made it ready. Only one question about approval keys is open at a time. An allow request joins an open question about the same key. On Linux, if the service asked by itself and got no answer, the caller can ask once more after that question ends, provided the same entry still needs approval.

The waiting device never receives the question. An interactive yes here, or a yes with a fitting proof from one of the eligible paired devices, saves the entry as taken even if the caller is no longer waiting for the reply. A no takes it off the list. No answer leaves it as it was. Allowing one already taken doesn't ask again. `ck config approvers allow` exits with an error if the device wasn't allowed; the wire reply is still the list.

`allow: false` takes the entry off the list at once without asking: it only takes authority away. The entry stays as `removed`, so that a mistake can be undone with `allow: true`. It can't approve, it starts no question by itself, and a proof from it counts as one from an unknown key. It goes when Connected Devices ends the key or the person pairs the device again, and it starts anew when the device offers the key. An entry of kind `vault` goes at once. Changes use the same audit and `approver.changed` notice as other changes to the list.

**`approver.start_anew {}`** replies with `{"op":"approver.start_anew","result":"started_anew"}` or `"result":"nothing_to_do"`. It is for a computer on which the service's own question about a [new identity](#keys-that-may-approve) can't be answered, such as a server without a screen. It does something only while the last `approver.take_over` of the running Connected Devices was refused with `approver_computer_changed`. Otherwise it answers `nothing_to_do` at once and asks nobody, so a program can always send it after a new identity. The question is the one that the service asks by itself. It is asked only on this computer; on Linux it appears in the terminal of the program that sent the request, if that program has made it ready. After an interactive yes the service saves the empty list, restarts Connected Devices and answers `started_anew`. A no or no answer changes nothing and is refused with the usual codes, `operator_declined` or `operator_presence_unavailable`. Only one question about approval keys is open at a time: if the service's own is open, this one waits until it has ended, and then answers `nothing_to_do` if a yes there has already started the list anew. `ck config approvers start-anew` sends this request.

Refusals: `approver_revision_old` (the list changed; read the list again), `approver_id_unknown` (no such entry), `approver_local_required` (the desktop app needs this computer's entry to sign approvals given here), `approver_cannot_allow` (a vault-held key can't approve), `caller_not_authorized` (not a direct local owner connection), `invalid_control_body` (bad request), and `approver_store_unavailable` (the list can't be read or written). See [recorded samples](../vectors/approver-list-v1/README.md).

## 6. Advertised capabilities

The daemon advertises capabilities to modules in `HELLO_ACK.subc_capabilities`
and to clients in `server.describe.capabilities`. Both advertise the settings
capabilities under the same conditions. Daemons before 0.50.33 advertised them
only in `server.describe`.

| Capability | Meaning |
| --- | --- |
| `manifest_registration_v1`, `channel_lifecycle_v1`, `ping_pong_v1`, `session_attach_v1`, `admission_facts_relay_v1` | Baseline features every current daemon has: module registration by `HELLO`, the route lifecycle, `PING`/`PONG`, `BindIdentity` on `route.open`, and the admission-facts relay. They carry no further contract; a client does not need to check them. |
| `scopes/v1` | `route.open` accepts `scope`, and `scope.*` ops exist. |
| `scope-personal/v1` | The daemon accepts personal scope records and sends their stamps only to modules that declare the same capability. |
| `scope-workdir/v1` | Scope records accept optional `workdir` and `project_id`, fixed per epoch and not authority-gated. Binds carry them only to targets whose manifest `capabilities.provides` declares this capability; older targets' bind bytes stay unchanged. Scoped activity entries include them, and bound scoped workdirs contribute to live roots alongside bind roots. See [`scopes.md`](scopes.md) for validation and epoch refusal codes. |
| `route-role-versions/v1` | `route.open` accepts `role_versions` and copies it to the bind. |
| `catalog-events/v1` | `catalog.list` carries each module's declared `events`, so an entry without them means the module declares none. |
| `accepting-drain/v1` | Modules declaring it in `manifest.capabilities.provides` can keep accepting work while preparing for restart or reload. During that phase `supervisor.list` keeps `state: "draining"` and includes `accepting_drain: true`; the field is omitted otherwise. Without a configured limit such a drain may take 10 minutes instead of 30 seconds. `drain_timeout_ms` in `supervisor.list` says so once the module has registered; before that it reports 30000. |
| `scope-bind-proof/v1` | Scope records may carry `bind_proof_sha256`, and scoped opens must present the proof. |
| `scope-bind-proof/v2` | Bind proofs are required only from non-attested openers; reserved modules are exempt. Advertised alongside v1. |
| `scope-replace-if-idle/v1` | Scope records may request atomic idle-only epoch/proof replacement; scoped opens may hold connection presence across route closures. |
| `activity-ledger/v1` | The `activity.*` ops exist. |
| `app-trust-expected-cdhash/v1` | macOS only. `app.trust` accepts `expected_cdhash` and refuses a changed build before prompting or using the already-trusted shortcut. Older macOS daemons ignore the member, so send it only when this capability is present. |
| `config.settings/v1` | A config runtime is active and channel-0 settings reads and watches are available to authorized readers. |
| `config.settings.projects/v1` | Project settings are enabled in that runtime. Workspace and project edits, project show and delivery, opted-in project watch rows, and the project-specific refusal codes are supported. |
| `fleet-setting-list/v1` | Beside `config.settings/v1`. The daemon reads a shared setting whose signature covers a list of digests ([section 5.2](#52-configfleet_deliver)), so a person can confirm several settings at once. It speaks for this computer only: an app signs a list only when it knows this of every computer of the person, because a daemon without it refuses each of those settings. Since 0.75.2. |
| `operator-confirm-answer-at/v1` | `HELLO_ACK` only, never `server.describe`, because only modules send `operator.confirm`. The request accepts `answer_at`, and the reply then has `answered_at` and `interactive`. See [asking only at this computer](#asking-only-at-this-computer). |
| `approver-list-start-anew/v1` | `HELLO_ACK` only, together with the `approver.*` operations. `operator.confirm` of Connected Devices accepts `approver_list`, so that [one yes](#one-yes-for-a-new-identity-and-its-list) also starts the list of approval keys anew. |
| `approver-list-place-adder/v1` | `HELLO_ACK` only, beside `approver-list-start-anew/v1`. `approver_list` can be `"place_adder"`, so that the [device that adds this computer](#a-place-for-the-device-that-adds-this-computer) with a code can approve what it asks for. |
| `operator-confirm-words/v1` | `HELLO_ACK` only. `operator.confirm` accepts [optional facts for the system window](#words-for-the-system-window). |
| `presence-request-words/v1` | Relay manifest capability. `presence.request` may carry `words` beside `summary` when the relay lists it in `capabilities.provides`. |
| `hub-commands/v1` | `server.describe` only, never `HELLO_ACK`. The `ck` installed with this daemon has `ck hub status`, `ck hub move` and `ck hub join`; `ck` and the daemon ship and are placed together. An app checks it before telling the person to run one of them. |
| `operator-prompt-setup/v1` | `server.describe` only, never `HELLO_ACK`, on every system. The `ck` installed with this daemon has [`ck setup operator-prompt --stream`](ck-json.md#only-what-an-administrator-has-to-allow), with which an app sets up what only an administrator can allow, and on Windows PowerShell 7. An app checks it before it shows a button for that. |
| `settings-protection/v1` | `server.describe` only, never `HELLO_ACK`, and only beside `config.settings/v1`. Turning Settings protection on leaves running modules alone where a new start would change nothing, and every module starts again after a restart. An app offers "Turn on" only with it. Services before 0.25.41 could keep modules off. |
| `stop-ends-helpers/v1` | `server.describe` only, never `HELLO_ACK`. `supervisor.stop_for_update` takes `end_helpers`. |
| `config-level-all/v1` | `server.describe` only, never `HELLO_ACK`. Supports `config.plan_level_all` so that choosing a safety level writes matching defaults too. |

A client checks for a capability before sending a field or op that depends on
it. Modules supporting older daemons must check `server.describe` when
`HELLO_ACK` omits a settings capability.
