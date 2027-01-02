# ck and ckni output contracts

`ckni` is the non-interactive name of the `ck` executable. Use it for the
versioned JSON contract below. `ck --json <command>` retains its original
piped JSON bytes and shapes, even on a terminal: no ANSI, progress, or implicit
wait for a module to become healthy. A module action returns its acknowledgement.
Stack stop/start, doctor, hub move and hub join wait for completion instead.
Place `--json` before the command (built-ins also accept it in their tail).

## Plain output coverage

Only **`health` (overview), `module list`, and `activity`** have ckni tables:
headers, aligned columns, words instead of glyphs, fixed units, `-` for absent
values, no color, no list trimming, and diagnostic detail only with `--verbose`.

Every other built-in prints piped `ck` plain text: `health <module>`, `module
status`, `module logs`, `module stderr`, `module terminals`, `module rescan`,
`module release`, `module restart` (including `--swap`), `module stop`, `module
start`, `routes`, `catalog`, `provenance`, `daemon`, `daemon triage`, `daemon
lint`, `doctor`, `machine`, `machine show`, `machine adopt`, `backup`, `quota`, `setup`, `upgrade`, `hub`,
`stack`, `mcp`, help and version. These are not covered by the
three-table formatting guarantees.
Under ckni, setup refuses where ck would ask, and
`doctor --agent` is refused because it can ask for a login and runs Pi's
terminal app. `doctor --agent --forget` does not prompt and works under ckni.
Under either name, `upgrade` can ask about backups when stdin and stderr are
terminals; `upgrade --undo --forget` requires terminal confirmation.
Under both names, `stack stop`, `stack start` and `stack restart` ask the person through
the system approval dialog, including with `--json`, and exit 2 if approval is declined
or cannot be obtained. `upgrade --undo` and `doctor --fix` (when it attempts an undo) do the
same if the service's setting `confirm_update_undo` is on. While it is off, they show what
the undo does, and ask for a plain yes if stdin and stderr are terminals. The doctor streams and issue preview have their own contracts below.

## For apps: a call or a command

An app connects to the service itself and uses calls. It starts `ck` only for
work that goes on while the service restarts. A page of an app never asks the
person to type a command for something that CortexKit can do.

| What the person wants | Use |
| --- | --- |
| Restart, stop or start one part | `supervisor.restart` and `supervisor.set_enabled` on channel 0. They ask only when `confirm_module_control` is on; [one yes](control-plane.md#module-control-approval) then covers the connection for 30 minutes |
| See, approve or take back a settings change | `config.status`, `config.plan`, `config.apply`, `config.revert` |
| Devices that may approve | `approver.list`, `approver.decide`, `approver.start_anew` |
| A computer that looks like a copy | `machine.status`, then `ck machine replaces-old`, `use-again` or `keep-both`, which have no JSON form yet |
| Update, or finish an update | `ck upgrade --stream` |
| Install, add or remove parts | `ck setup --stream` |
| Check and repair | `ck doctor --json --stream` |
| Join or move the message hub | `ck hub join --stream` |

Calls of a single part, such as its own settings or accounts, are in that
part's documentation.

## JSON conventions and exceptions

For the schemas below, an existing object gains a top-level string `schema`;
an existing array becomes `{"schema":"…/v1","entries":[…]}`. All original
fields and nested values are retained for raw JSON payloads, including optional
fields introduced by a newer daemon. Activity and catalog output include only
fields this version of ck knows; extra fields from a newer daemon may be omitted.
Objects are pretty-printed except in streams. Object key order
is not a contract. Null, absent, zero, and empty collections are distinct.
Consumers should ignore unknown fields. A schema version identifies the CLI
envelope, not the version of a module's metrics or nested management payload.

With `activity --follow` or `module logs <module> -f`, stdout is JSONL:
one complete object per line, including the initial entries, and each object
has `schema`. Empty streams emit no placeholder. Errors and log filter counts
go to stderr, never into the stream. Interrupting a stream stops watching; it
does not undo recorded activity. Activity emits the initial query newest first,
then follows new matching entries, including entries recorded while the initial
query was being printed.

Under `ckni`, the following commands have no JSON form and are refused before execution,
with exit 2 and `ckni: usage: <command> has no JSON form` on stderr (followed
by the help next step). Bare `ckni --json` is help and is refused too.
Terminal `doctor --agent` (including with `--forget`) is also refused under
`ck --json`. That row covers the terminal talk; `ck doctor --agent --stream`
writes the doctor stream described below.

| Command | JSON classification |
| --- | --- |
| `setup` | no JSON form |
| `upgrade` | no JSON form |
| `daemon lint` | no JSON form |
| `doctor --agent` | no JSON form |
| `module check-script` | no JSON form |
| `machine replaces-old` | no JSON form |
| `machine use-again` | no JSON form |
| `machine keep-both` | no JSON form |
| `backup on` | no JSON form |
| `backup off` | no JSON form |
| `backup now` | no JSON form |
| `help` | no JSON form |
| `version` | no JSON form |

The following outputs are exceptions to the versioned JSON forms:

- `--ck-build-shape` and `--ck-cli-face-reserved-names`: machine probes read
  by setup; their bytes are identical under both executable names, even with
  `--json`.
- The terminal app: bare ckni is refused with usage, not launched.
- External faces: pass-through, as described below.
- `module restart` (including `--swap`), `module stop` and `module start`:
  retain piped ck output in both plain and JSON modes. JSON has **no schema
  added**: `{op:"supervisor.ack", module_id,
  applied, state, daemon, module}`. `daemon` is the responding connection-file
  path and `module` is its roster record (or `{}` when absent). Acknowledged
  restart/start/stop is not a promise of eventual healthy/stopped state.
  On operational failure `ck --json` can instead emit
  `{schema:"ck.error/v1", code:string|null, message:string, exit:number}`.
  Invalid flag combinations remain usage errors with no stdout.

### `ck.mcp.apps/v1`

`ck mcp --json` writes one `ck.mcp.apps/v1` object. `entries` lists known
installed apps and apps with a CortexKit MCP connection. Each row has:

| Field | Type and meaning |
| --- | --- |
| `app` | App harness name. |
| `installed` | Boolean. A local app or its settings were found. |
| `connection` | `connected`, `not connected` or `can't tell`. A live session or a matching MCP entry counts as connected. |
| `groups` | Rows with `name` (`files`, `commands`, `search`), `owner` (`app`, `cortexkit`, `both`, `neither` or `unknown`), `replaceable` (boolean) and `with` (the name of a group that must go with this one, or null). |

### `ck.mcp.replace/v1`

`ck mcp replace <app> <group>[,<group>...] --json` writes `ck.mcp.replace/v1`.

### `ck.mcp.give-back/v1`

`ck mcp give-back <app> [<group>...] --json` writes `ck.mcp.give-back/v1`.
Both include `app`, `groups` (an array of group names), `restart_required`
(boolean) and `message` (text for the person). They include `files_notice`
only when the app is set to use CortexKit's file tools.

An invalid app, group or group pair is a usage error (exit 2). A refusal
or error changing settings also uses the usual `ck.error/v1` contract.
`mcp_app_not_connected` means the app must be connected before replacement.
`mcp_app_is_running` means the app must be closed before replacement.
`mcp_app_activity_unknown` means the gateway could not confirm that the app is closed.
`mcp_both_tool_sets` means one side changed and the command can be run again.
`ck doctor` reports `mcp.replacement_disagrees` with `app`, `both`, `neither`
and the repair `command`, or `mcp.replacement_ignored` with `app` and `groups`.

Recorded samples: [list](../vectors/ck-mcp-v1/apps.json),
[replace](../vectors/ck-mcp-v1/replace.json),
[give back](../vectors/ck-mcp-v1/give-back.json).

### Settings for all computers

`ck --json config fleet [<module>]` and `ckni --json config fleet [<module>]`
print one object without a `schema` field:

```text
{op:"config.fleet", record_status_available:bool, modules:[{module_id, settings:[
  {pointer, value?, source, stored_record?, pending_record?}
]}]}
```

Each setting is identified by its JSON pointer. `value` is the effective value
from `config.show` (omitted if not set), and `source` is `all_computers`,
`this_computer`, or `default`. A reported module with no settings for all
computers has `settings: []`. The two record fields, when present, are state
strings for the stored record and a newer pending record. When the service
does not support reporting record status, the command still exits 0 and prints
the available settings with `record_status_available: false` and no record
fields. With `record_status_available: true`, an omitted record field means
there was no corresponding record reported for that setting.

### Settings of one module

`ck --json config show <module>` prints the whole `config.show` reply without a
`schema` field. `notes` and the other members are described in
[Module settings](control-plane.md#module-settings). Without `--json` it lists
each setting with its value, where the value comes from, and the notes.

### Devices that may approve

`ck config approvers --json` prints one `approver.list` reply without a `schema`
field. `ck config approvers allow <id or name> --json` and `ck config approvers
remove <id or name> --json` print the `approver.decide` reply, which is the list
after the request. With no answer to an allow question, the device still waits.
Use the entry ID if more than one device has that name. If the service refuses
the change as `approver_revision_old`, read the list again before deciding.

`ck config approvers start-anew --json` prints the `approver.start_anew` reply:
`{"op":"approver.start_anew","result":"started_anew"}` after a yes, or
`"result":"nothing_to_do"` when Connected Devices has no new identity. Then nobody
is asked, nothing changes, and the exit code is 0 as well. A no or no answer is an
error with the service's code, such as `operator_declined`.

See [Approval list for the owner](control-plane.md#approval-list-for-the-owner)
for the wire fields and other refusals.

### In-place daemon upgrades

`ck --json daemon upgrade --in-place` and `ckni --json daemon upgrade --in-place`
print one object with no `schema` field:

```text
{outcome, reason?, attempt_id?, daemon_pid, carried, restarted, stopped, blocked, build}
```

`daemon_pid` is the original daemon's PID. The four arrays contain module IDs:
`carried` modules resumed their original processes, `restarted` modules were
started again, `stopped` modules were not started, and `blocked` modules were
left alone because the daemon could not verify the old process. On an unknown
outcome, the arrays reflect only the dispositions observed so far. `build` is
`{core_version, build_git_sha}` from the daemon (the SHA may be `null`), or
`null` if the daemon did not advertise its identity.

| `outcome` | Exit | Meaning |
| --- | --- | --- |
| `upgraded` | 0 | The same daemon PID reported this attempt complete, and each carried or restarted module is serving. |
| `refused` | 3 | The daemon or CLI refused before making any change; `reason` is the refusal code. |
| `failed` | 4 | The matching attempt failed or has blocked modules. `reason`, when known, is the failure stage or `blocked`. |
| `unknown` | 5 | Completion could not be confirmed within the poll window. The upgrade request was not retried. |

`attempt_id` is omitted if no attempt could be identified. Usage, discovery,
and initial connection errors still use stderr rather than this report.

## Causes

`ck --causes` prints the `ck` cause catalog offline. The same bytes ship beside
the release archives as `causes-ck.json`. A `causes` member adds facts for
translation beside the existing state, reason, or text; it does not replace
those fields. Entries from the service or a module keep that producer's owner.

## Moving the hub

Use `ck hub move <computer> [--wait <minutes>] [--json]` to move the message-bus
hub. Name a paired computer or this computer by its name or full fingerprint.
Callosum asks you to approve the change. Each computer reconnects to the new
hub and sends its own data; nothing is copied directly between hubs. `hosted`
is not available yet.

The CLI reports changes every two seconds and waits up to 15 minutes by
default. Use `--wait` with a positive whole number of minutes to change that
limit. It exits 0 when every reachable computer is done and lists any offline
computers, which finish when they reconnect. Computers that are still
connecting are not counted as offline. If the wait expires, the CLI prints
the latest table and exits 2; the move continues without it. A refused move
prints the reason to stderr and exits 1. `ck hub status [--json]` shows one
snapshot for the hub this computer has selected without starting a move.

With `--json`, both commands print one final [status object](#ckhubstatusv1)
to stdout, including when a move's wait expires. In `ckni` the move uses
[`ck.hub.move/v1`](#ckhubmovev1) to label the same shape. Progress lines are
suppressed; errors and notices go to stderr.

## Joining a fleet

When paired computers started with separate hubs, run
`ck hub join <computer> [--json]` on the computer giving up its hub. Use the
name or full fingerprint of a paired computer in the fleet you want to join.
If that fleet's hub is on another computer, pair with the hub computer first.

Approve the hub change, then review and confirm the changes to shared records.
A computer already in the fleet must be awake and connected to make the report
available. If you decline the report or stop waiting for it, this computer
stays on the fleet's hub; run the same command again to resume the join. Once
approved, the join continues even if the CLI stops waiting. The command exits
0 on completion, 1 on refusal, and 2 when the wait expires.

With `--json`, progress lines (including the printed report) are suppressed.
Once the hub change was accepted or a pending join was found, one final
[join object](#ckhubjoinv1) goes to stdout. Errors and notices go to stderr.

An app drives the same join with [`--stream`](#ckhubjoineventv1).

## Other completion reports

`stack stop`, `stack start`, and `stack restart` are exceptions to the rule
against implicit waits, not exceptions to schema versioning. Both executable
names return a versioned completion report, not an acknowledgement. Their
process exit code is the report's `exit`, including when nonzero.

`doctor` and `doctor --fix` also return a versioned completion report under both
names. The process exit code reflects the checks, any attempted revert and any
report write failure. Unlike the stack and upgrade completion reports, doctor's
top-level `ok` describes only the findings, not the process exit code.

`doctor --agent` exits 0 once Pi has run, regardless of Pi's exit code;
1 on an install, sign-in, session-folder, report, prompt or launch failure;
and 2 on a usage error or refusal. It requires terminal stdin and stdout,
diagnoses only the default local stack, and cannot run under ckni or inside
a rescue session.

`doctor --agent --forget` exits 0 if the local rescue login was deleted or
was already absent; 1 if it cannot safely check or delete that file; and
2 on a usage error or refusal, including from inside a rescue session.
It works without a terminal, under ckni, and with a connection file specified.

**External faces (`ck-<domain>` executables) are not covered by these guarantees.**
Both names pass through their output, ANSI, JSON, stderr and exit status
unchanged. Flags after an external domain are passed verbatim to that face;
a dispatcher `--json` does not wrap or reinterpret its output.

## Schemas

The shapes below use `string`, `number`, `boolean`, `null`, `[]` (array), and
`{}` (object) as type notation, not literal example output. `?` denotes an
optional field. Most daemon-backed objects keep their existing `op` field.
`JSON` means any JSON value. Named record labels refer to shapes described in
this document. No table truncation or terminal escaping changes JSON data.

### `ck.module.list/v1`

`module list`: `{schema, op:"supervisor.list", generation:number, modules:[Module]}`.
`Module` is the complete supervisor roster entry: `module_id`, `state`,
`enabled`, `live`, `health`, configured enablement, restart counts and policy,
drain budget, exit/retry/resource data, and pending-reload evidence when the
daemon supplies them. The JSON is the roster, not the joined ckni plain table;
it does not invent PID, uptime or build fields from other sources.
`health` is the effective health; rows pass through the daemon's optional
[`observed`](control-plane.md#observed-module-health) member.

### `ck.hub.move/v1`

`hub move <computer>` returns the same shape as [`hub status`](#ckhubstatusv1).
`ckni --json` adds `schema:"ck.hub.move/v1"`; `ck --json` does not add a schema field.
If the wait expires, `causes` on the snapshot says why it ended; a computer's `causes` stays on its row as in `hub status`.

### `ck.hub.status/v1`

`hub status` returns:

```text
{computers:[{name:string, fingerprint:string, this_computer:boolean,
             state:string, message?:string, hub_id:string|null,
             entorhinal_state:string|null}],
 new_hub_id:string|null, hub_fingerprint?:string,
 removed_computers?:[{name:string, fingerprint:string}]}
```

A computer's `causes` is on its row beside `message`.

`ckni --json` adds `schema:"ck.hub.status/v1"`; `ck --json` does not add a
schema field. The local computer comes first, followed by peers in fingerprint
order. A row's `hub_id` is the ID its ck-bus reported, which may still be the
old hub. In a move view, `new_hub_id` is null until the chosen hub computer
reports a live link with a hub ID. When a hub computer is selected and no
move is reported, `hub status` leaves `new_hub_id` null and includes
`hub_fingerprint` to identify the selected computer, even if its bus hub ID
is unavailable. Move output does not include `hub_fingerprint`.
`entorhinal_state` is `installed` after the registry has been verified on the
hub, `seeding` while replay and verification are underway, `fenced` when writes
are blocked and need operator attention, or `backfill_incomplete` when the
local registry copy has not caught up.
`join_pending` means the computer is waiting to join a fleet. The
`entorhinal_state` field is null if no answer was read.
`message` (since `ck` 0.25.40) is finished text for a person, to show instead of
the state. On the local computer's row, with the state `unknown`, it says why this
computer isn't connected to its hub, if the Message Bus gave the reason. On another
computer's row (since 0.25.41) it says that the two must be paired again, with the
command: that computer was removed from the account and came back. On any row with the
state `needs_attention` (since 0.25.48), it says that this computer and the others
changed their shared lists separately after a common beginning. Nothing is lost then,
but this version can't join them again. `ck` says so when `entorhinal_state` is `fenced`
and the computer is connected to another hub than the one its records are from. Any other
`needs_attention` has no `message`.
`removed_computers` (since `ck` 0.25.41) names the paired computers that were
removed from the account and have no access to this hub any more, until somebody
unpairs them. Only `hub status` on the hub itself has it, and only when there is one.

| `state` | Meaning |
| --- | --- |
| `connecting` | The paired computer's tunnel is coming up. |
| `waiting_for_new_hub` | A hub move is under way and the link to the new hub hasn't been confirmed. |
| `no_hub` | The computer has no message hub yet (since `ck` 0.25.80). |
| `is_the_hub` | This computer is the selected hub in a settled status snapshot. |
| `on_hub` | A live bus link to the settled hub was reported. Without an identified hub computer, this state also covers a live link with Entorhinal installed. `hub_id` can be null. |
| `unknown` | Which hub the computer uses could not be confirmed. |
| `sending_data` | Linked to the selected hub; Entorhinal hasn't reported it installed there yet. |
| `join_pending` | Waiting for join confirmation on that computer. |
| `done` | Linked to the selected hub, with Entorhinal installed on that hub. |
| `offline` | Not reachable. During a move, it finishes when it reconnects. |
| `needs_attention` | Entorhinal is fenced and needs operator attention. |

### `ck.hub.join/v1`

`hub join <computer>` returns:

```text
{hub_id:string|null, state:"connecting"|"join_pending"|"applying"|"done",
 report:JoinReport|null, id_changes:[{kind:"project"|"agent", old_id:string, new_id:string}]}

JoinReport = {state:"review"|"applying"|"done", hub_id:string, report_digest:string,
              summary:[string], agents:[{agent_id:string, name:string, workspace_id:string,
                                         renamed_to?:string, merged_into?:string}],
              projects:[{old_id:string, new_id:string, name:string, matched:boolean,
                         placement_changed:boolean}],
              workspaces:[{workspace_id:string, merged:boolean}],
              profile_differs:boolean}
```

`ckni --json` adds `schema:"ck.hub.join/v1"`; `ck --json` does not add a schema
field. The report is the most recent one read, or `null` if none was available.
The state describes where the command stopped, not the state of the report.
Before the link has been confirmed, `hub_id` is null. The completed result
lists changed IDs; a Fonso (your long-lived AI partner) ID appears only if the Fonso was merged into the
fleet's Fonso.

If the lists split from the selected main computer's, `--json` and the non-interactive `ckni` executable read the preview under `split` and exit 1 without choosing or applying it. See the `split` event below for the preview fields.

### `ck.hub.join.event/v1`

```text
ck hub join <computer> --stream [--yes-if-empty]
ck hub join --stream --resume
```

The join for the Alfonso app. It asks before it changes anything, says what comes
along, and follows the join to its end. `<computer>` is the name or the fingerprint
of a paired computer, or of this computer in the case described below. Pass the
fingerprint, because two computers can have the same name. `--resume` takes no
computer and goes on with the join that waits or runs on
this computer, for example after the app was closed. A second start for the same
computer goes on with that join too. No other argument is allowed but `--subc`
before the command. `--json` and `--cancel` are refused.

The envelope and the input are those of [the setup stream](#cksetupeventv1): sorted
JSON Lines with `schema: "ck.hub.join.event/v1"`, `seq` and `type`, first `start`
and last `end`. `question`, `prompt`, `prompt_end`, `error` and `end` have the same
members, and stdin takes the same `answer` and `stop` lines. A line that isn't
valid gives an `error` with the code `bad_command`, and the question stays open.
The `sentence` of that `error` is about the app's line and isn't for the person.
Stdin that ends counts as "Not now" for a question that is open or still comes.
`stop` and Ctrl-C end the stream with exit code 130. A join that was confirmed goes
on after that. Exit 2 with empty stdout indicates an older `ck` without the stream.
Ignore types, members, phases and codes that you don't know.

The texts are written for a person in the app. They say "main computer" for the hub
and name no command and no module ID.

| Type | Fields and meaning |
|---|---|
| `start` | `version` (of `ck`) and `computer`, the name of the other computer. With `--resume`, that is the computer that this one has chosen, or null. |
| `before` | What this computer has of its own, read on this computer alone, before anything changes: `empty` and `items`. Not with `--resume`. |
| `phase` | `phase` and `text`, when a step begins. A phase can repeat. |
| `question` | `kind` is `confirm_join`, `confirm_report`, `confirm_split` or `remove_again`. See below. |
| `prompt`, `prompt_end` | The step can ask "Verify it's you" on this computer. The question may not come, depending on the settings of this computer. The `text` of the phase before says who asks. |
| `report` | What the join does, once it is known. See below. |
| `split` | The preview when this computer and its current main computer have different shared lists. |
| `stopping` | `changed`, as for `failed`. An `end` with exit code 130 follows. |

Just before `end` stands one line that says how it ended:

| Type | Fields and meaning | `exit_code` |
|---|---|---|
| `done` | The join is finished: `text`, `result` and `id_changes` as in [`ck.hub.join/v1`](#ckhubjoinv1). `result` is `joined`, or `arrived` when this computer had nothing to bring along and there was no report. A Fonso with a new name has a change of the kind `agent_name`, `{kind, agent_id, old_name, new_name}`. | 0 |
| `stays` | `text`. The other computer has joined this one, so this one is the main computer. | 0 |
| `already_joined` | `text`. Both computers share one main computer already. | 0 |
| `continues` | `text`. The time limit of 15 minutes was reached. The join goes on by itself, and `--resume` follows it. | 0 |
| `not_now` | `text` and `changed`. The person chose "Not now". | 0 |
| `nothing_to_join` | `text`. `--resume` found no join. | 0 |
| `failed` | `code`, `sentence` (what happened), `next` (what the person can do), `retry` (whether the same command can succeed later) and `changed`. | 1, or 2 for `bad_args` and `ckni` |

`changed` is false only when it is certain that this computer still uses the main
computer it used before. When it is true, this computer uses the other one already
or may do so, and its own projects and Fonsos wait. `--resume` goes on from there.

**Sync again (samples v1.7).** A named join to the main computer that is already
selected may go straight to `split`, without `before` or a change of main
computer. If this computer is the selected main computer and
`hub.reconcile_status` reports `pending_review`, its own name or fingerprint
also goes straight to `split`. The other side is an earlier state of this computer.
Without a pending review, naming this computer itself is refused.

The preview has `cause` (`lists_parted` or `hub_log_gap`), `text`,
`blockers` (sentences), `keep`, `removals`, `not_kept`, `review`, `added`,
`added_more`, `permissions_note` and `offline` (computer names). Each row has
`item` (the entry ID), `kind`, `name`, `action`, `from`, `renamed_to`, `choices`
and `default`. Missing names and unavailable defaults are null. `review` is
for changes whose category this version doesn't recognize and has no `default` member. A `remove_again`
question names the computer that needs removing. A successful removal prompts
another preview; a failed removal ends with its exit code. Any other blocker
ends the join without applying the preview. Changes that settle themselves are
not in the preview.

Since v1.7, a `remove_again` question includes `computer: {name, fingerprint}`
when the computer is identified. A split row with `from` can also include
`from_computer: {name, fingerprint}` when Fonsos and Projects supplies the
writer's identity. `ck` does not look up a writer by name.

`split.blocker_details` describes the blockers as objects with `kind`,
`sentence`, and optional `computers` and `modules` arrays. The existing blockers
come first in the same order, one for each sentence in `blockers`; a final
`permission_recovery.blocked_modules` entry may make the list longer. Display
these details instead of `blockers` when they are present, never both. `kind`
is the blocker code (including codes this version of `ck` does not recognize).
`computers` contains `{name, fingerprint}` objects; `fingerprint` is absent when
Fonsos and Projects identifies a computer by name alone. Display that name but
do not offer actions that need its identity. `modules` contains `{id, name}`
objects, with the ID also used as the name when `ck` has no name for a part.
Empty arrays on a detail are omitted.

`confirm_split` follows the preview. To confirm, send `choice: 0` with an optional
`choices` object keyed by `item`, for example:

```json
{"type":"answer","id":1,"choice":0,"choices":{"00000000000000000000000000000005":"leave"}}
```

Use only choices offered by the row: `keep`, `leave` or `apply_again`. A missing
required choice (including a removal or `review` row), unoffered choice, unknown
item or an index array is `bad_command`; the question remains open. `choice: 1`
and `choice: null` leave the lists as they were. `--yes-if-empty` never answers
`confirm_split`. If the lists change before applying, the next `split` has
`changed: true` and shows only new and changed rows, with `withdrawn` listing
entry IDs that are no longer in the preview; the next question's
`retained` object names the choices kept for identical rows. A second such
change ends with `split_report_changed`.

The reconciliation phases are `comparing_lists`, `joining_lists`, and
`waiting_permissions`; progress can include `done` and `total`. `--resume` or a
named join follows an accepted reconciliation without asking again. Its `done`
has `result: "joined_again"`, `backup_path`, and `permissions: "on"` or
`"paused"`. `"paused"` includes `offline` and still exits 0. Since `ck` 0.25.85 it
also has `blocked_parts` if parts of CortexKit on this computer haven't paused
their shared permissions yet: their names, or the ID of a part that `ck` has no
name for. It is left out when there are none. Since the same version,
`waiting_permissions` can last about 20 seconds. If every computer reports in that
time, `permissions` is `"on"`; otherwise `offline` names the computers that were
missing at the last answer. `offline` leaves out this computer, here and in `split`.
If only this computer is missing, `offline` is empty and `text` says so. `stopping`
can also say that the work continues.

Other split failures include `split_blocked` and `permission_recovery_unavailable`.
Since `ck` 0.25.85, `guards_pending` means that nothing was joined, because parts of
CortexKit on this computer haven't paused their shared permissions. `sentence` names
them if they are known. It can come before the first `split` or any later one: `ck`
says in a `comparing_lists` phase which parts it waits for, and gives them about 10
seconds before it shows the preview. It can also come after `confirm_split`. Since the
same version, every refused join of split lists says that nothing was joined: `devices_unavailable` if Connected Devices on this
computer isn't ready yet, and `split_blocked` with the other code in `refused_with`
if `ck` doesn't know that code. `join_unconfirmed` only means that no answer came.
The failure `lists_parted` means that this version of Fonsos and Projects can't put
the lists together, and sets `retry: true`. A newer version may not be out yet, so show `next` as it is.

Since v1.7, a `failed` event for parts that haven't paused includes
`blocker_details` in the same shape. Its one detail has kind
`permission_recovery.blocked_modules` when the preview was waiting for those
parts, or `guards_pending` when the service refused the confirmed join. Its
`sentence` is the event's existing `sentence`.

**`before`.** Each item has `kind` and `count`, and most have `names`, at most 20.
`count` can be larger than the number of names. New kinds can come later.

| `kind` | Counted |
|---|---|
| `fonsos` | Active Fonsos. Always there, also with 0. |
| `projects` | Projects. Always there. |
| `workspaces` | Workspaces. Always there. |
| `workspace_memories` | Memories of the workspaces, which go out of sight after the join. `names` are the workspaces that have some. Left out at 0, and when Context and Memory Manager isn't there or doesn't answer within 5 seconds. |
| `permissions` | Lasting permissions, which are asked again after the join. It has no `names`. `count` is null when a module couldn't list its own. Left out at 0, and when Approvals isn't there or doesn't answer within 5 seconds. |

`empty` is true when this computer has no Fonso, project or workspace at all. The
join then needs no review. A retired Fonso isn't counted, but it makes `empty`
false. The other kinds never do. If the Fonsos, projects and workspaces can't be
read, the stream ends with `failed`, code `contents_unread`.

**Questions.** `confirm_join` comes before the hub is chosen. "Not now" there leaves
everything as it was. `--yes-if-empty` leaves the question out when `empty` is true.
`confirm_report` comes after the report, and only when

- a Fonso stays behind or becomes one with another, which nobody could know before;
  the `body` has a sentence for each,
- or nobody has said yes yet: with `--resume`, on a hub that was chosen earlier, or
  when a computer that was empty has something now.

A new name alone doesn't ask. If the report changes before it is confirmed, the new
report comes, and a question by the same rule. If it changes once more, the stream
ends with `report_changed`.

**`report`** has `main_computer` (its name), `empty` (no row in `agents`, `staying`,
`projects` or `workspaces`), `fonsos`, `staying`, `projects` and `report`.
`fonsos` come along: `{name, renamed_to, merged, returning}`, where `renamed_to` is
null for a name that stays, `merged` says that the Fonso becomes one with one that is
there, and `returning` that it was there before. The names in `done` are the final
ones. `staying` are the Fonsos that stay behind: `{name, runs_on}`, where `runs_on`
is the name of a computer or null. `projects` is `{count, changing_place}`, with the
names of those that change place. `report` is the `JoinReport` of
[`ck.hub.join/v1`](#ckhubjoinv1) as the module wrote it, with every member that this
version of `ck` doesn't know. Its `summary` is written for a terminal and has IDs.

| `phase` | When |
|---|---|
| `waiting_for_computer` | The other computer hasn't said yet which main computer it uses. At most 60 seconds, or 20 if this computer is its own. |
| `waiting_to_be_joined` | Two computers settle it alone, and this one waits for the other. At most 20 seconds. |
| `choosing_hub` | This computer chooses the other main computer. Connected Devices can ask "Verify it's you". |
| `stepping_back` | Both chose each other, and this one goes back to itself. |
| `connecting` | |
| `reading_report` | At most three minutes. It ends within a few seconds with `lists_parted` if no report can come. |
| `joining` | The join is confirmed. CortexKit can ask "Verify it's you". |
| `finishing` | At most 15 minutes, then `continues`. |

**Two computers that both have nothing** can join each other at the same moment. With
`--yes-if-empty` and `empty: true`, both come to the same answer: the one that joined
the account later joins, by `account_joined_ms` of Connected Devices. When a time is
missing or both are the same, the one with the greater fingerprint joins. The other
one waits up to 20 seconds and ends with `stays`. If nobody has joined it by then, it
joins itself. If both have chosen each other after all, the one that was to stay
steps back and ends with `stays`. This run doesn't ask "Verify it's you" when a
person has just confirmed the pairing and Connected Devices provides
`hub-set-after-pairing/v1`. If Connected Devices wants the question all the same,
`choosing_hub` comes again, with a `prompt`.

| `failed` code | Meaning |
|---|---|
| `bad_args`, `ckni`, `not_installed`, `service_not_running` | Nothing was started. `ckni` means that `ckni`, the `ck` for scripts that never asks anything, was called. |
| `not_paired`, `several_computers`, `pair_with_hub` | The named computer isn't paired, its name isn't unique, or the main computer it uses is another one that this computer isn't paired with. |
| `hub_not_named`, `hub_unknown`, `hub_changed` | The other computer hasn't said which main computer it uses, said it unclearly, or has changed it since the question came. |
| `devices_unavailable`, `old_hub_unknown`, `status_unread`, `contents_unread`, `report_unreadable` | A part of CortexKit on this computer didn't answer. |
| `declined`, `asked_too_often`, `cannot_verify`, `app_only` | "Verify it's you" was declined, isn't asked again yet, couldn't be asked, or isn't allowed at this safety level. |
| `still_connecting`, `hub_unavailable`, `report_timeout` | The other computer can't be reached or didn't answer in time. `ck` up to 0.25.83 also has `computer_unavailable`, wrongly: a part of this computer hadn't answered. Newer versions say `hub_change_refused` then. |
| `hub_change_refused`, `hub_change_unconfirmed`, `join_unconfirmed` | The change wasn't accepted, or nobody knows whether it was. Since `ck` 0.25.71, `hub_change_refused` has `refused_with`, the code of Connected Devices, such as `join_archived_agents_present`, and `sentence` and `next` are its own words where it has some. |
| `lists_parted` | Since `ck` 0.25.48. This computer and the others changed their shared lists of Fonsos and projects separately after a common beginning. Nothing is lost, but this version of Fonsos and Projects can't put them together. |
| `pending_writes` | Changes of this computer aren't saved yet with the main computer it used before. |
| `report_changed`, `report_of_another_hub`, `no_join_pending` | The report isn't valid any more. Start again. |
| `join_residence_unknown`, `join_agent_retired_in_fleet`, `join_archived_agents_present`, `join_agent_archived_in_fleet`, `join_agent_conflict`, `join_agent_held_in_fleet`, `join_agent_name_unavailable`, `join_record_refused`, `join_hub_replaced`, `join_not_cancellable`, `join_member_removed` | Fonsos and Projects, which keeps the shared records, refused the join with this code. `sentence` says why. |

`causes` is on a `failed` event and on each `staying` row of a `report` event.

Recorded samples are in
[`vectors/ck-hub-join-stream-v1/`](../vectors/ck-hub-join-stream-v1/README.md).

### `ck.hub.join.cancel/v1`

`hub join --cancel` returns `{cancelled:true, hub:"own"}` when this computer's
own message hub is back. On installations without `hub-leave/v1`, success
instead returns `{cancelled:true, hub_id:string}`. The hub ID is 64 hexadecimal
digits, and success on those installations means only that the pending join
was forgotten.

A refusal returns `{code:string, message:string, detail:{causes:[...]}}` and
exits with status 1. `hub_leave_pending` uses the same shape but exits with
status 2: the work continues on its own. Run the same command again to check the
result. `detail.hub_setup_error`, when present, is a string explaining why the
message hub is not ready yet. `hub_leave_unavailable` means CortexKit needs an
update; the command does not try the older cancellation. Unknown codes and a
lost reply do not establish whether the cancellation happened.

`ckni`, the non-interactive command for scripts, adds
`schema:"ck.hub.join.cancel/v1"` with `--json`. `ck --json` does not add a schema
field.

### `ck.module.resources/v1`

`module resources`: `{schema, modules:[{module_id, state, spawn_generation?,
resources?, pid?}]}`. Read through the `inspect` module. Fields are copied from
the daemon roster; `pid` comes from a fresh spawn snapshot only when its
generation matches that roster entry. Missing data is omitted, never zero-filled.
The outer reply is always an object, never a bare array.

### `ck.module.profile/v1`

`module profile <id> [--seconds N]`: `{schema, module_id, pid, seconds, method,
threads:[{name, samples?, cpu_ms?, stacks:[{count, frames:[string]}]}],
idle_threads, truncated}`. `method` is an open string, currently `sample` on
macOS and `proc_threads` on Linux. Frames are leaf first. See
[ck-inspect](ck-inspect.md) for bounds and refusals. Plain output retains all
values in the bounded reply; `ck --json` returns the module's raw object, while
`ckni --json` adds the schema discriminator.

### `ck.health/v1`

`health`: `{schema, op:"supervisor.health", generation:number, modules:[Health]}`.
A health record carries `module_id`, `status` and optional summary, detail,
metrics, probe timing, counts and policy fields. `summary` is the module's
plain sentence for people; `detail` is its operator note. Metrics retain the module's own JSON
shape and units. An empty roster produces `modules:[]`.
The optional `observed` object contains `state`, `since_ms`, `counts`, and for
an observed failure, `reason` and `detail`. `status` is effective health. When
an observation overrides the module's report, `observed.module_status` preserves
the original status. See [observed module health](control-plane.md#observed-module-health).

### `ck.health.detail/v1`

`health <module>`: `{schema, op:"supervisor.health_probe", module_id:string,
status:"ok"|"degraded"|"failing", detail?:string, metrics?:JSON, summary?:string}`. This probes
one module rather than selecting the overview's cached record. Metrics are
module-defined JSON. An unknown module is an error on stderr.

### `ck.activity/v1`

`activity`: `{schema, entries:[activity_entry]}`. With `--follow`, each line is
`{schema, ...activity_entry}` instead. An entry carries `daemon_incarnation:string`,
`seq:number`, `at_ms:number`, `kind:string`, `module:string`, `summary:string`,
`details:{[key:string]:JSON}`, optional `subject:{type:string,id:string}` and
`actor:{principal:principal, scope_owner?:principal, agent_id?:string,
run_id?:string, flow_id?:string, project_root?:string, workdir?:string,
project_id?:string}`. A `principal` is `{kind:"reserved",module_id:string}`,
`{kind:"direct"}` or `{kind:"unverified"}`. Arbitrary details are retained
without rendering table summaries. Pagination and subscription cursors are not
printed.

### `ck.module.status/v1`

`module status <module>`: `{schema, module:Module, health:Health|null,
catalog:catalog_entry|null, last_exit_reason:string|null}`. The exit reason is
the latest matching terminal record's disposition detail, when available. A
module missing from the supervisor is refused.
The catalog record describes wire registration/readiness and may be absent
even when a process is running.
The `module` and `health` records retain their optional `observed` members.

### `ck.module.logs/v1`

`module logs` (no module): `{schema, files:[{module_id:string, lane:string,
path:string, size:number, last_timestamp:string}]}`. Size is bytes. An empty
census has `files:[]`. `-f` without a module still returns the census,
as one JSON object; it does not start a follower.

`module logs <module>`: `{schema, lines:[log_line]}`. An empty log has
`lines:[]`; an unknown module is refused. `log_line` is `{source:string,
line:string, timestamp:string|null, time_inherited:boolean,
level:"TRACE"|"DEBUG"|"INFO"|"WARN"|"ERROR"|null, tag:string|null}`.
`timestamp` is the parsed or inherited
UTC time; raw lines without a time keep null. In follow mode each initial or
appended line is `{schema, ...log_line}`, not a batch with a `lines` field.

### `ck.module.stderr/v1`

`module stderr <module>`: `{schema, op:"supervisor.stderr_tail",
module_id:string, capture:{state:"captured"|"incomplete"|"not_captured",
reason?:string}, entries:[stderr_entry], dropped_lines?:number}`.
Entries are `{kind:"line",text:string,truncated?:boolean,at_ms?:number}` or
`{kind:"process_start"}`. False `truncated`, absent timestamps and zero
`dropped_lines` are omitted. Raw capture lines are not reformatted.

### `ck.module.terminals/v1`

`module terminals <module>`: `{schema, op:"supervisor.terminals",
module_id:string, daemon_started_at_ms:number, entries:[terminal_entry],
dropped?:number, journal_skipped_lines?:number, journal_read_errors?:number,
journal_write_failures?:number}`. Zero counters are omitted. Entries carry
`at_ms:number`, `disposition:string`, and optional `daemon_incarnation:string`,
`exit_code:number`, `exit_signal:number`, `exit_kind:string`, and
`disposition_detail:string`. Known dispositions include `stopped`, `disabled`,
`failed`, `restarting`, `daemon_shutdown`; exit kinds include `clean`, `crash`,
`deliberate_severance`. Unknown wire strings remain intact.

### `ck.module.rescan/v1`

`module rescan [--dry-run]`: `{schema, op:"supervisor.rescan", added:[string],
removed:[string], changed_pending_reload:[string], unchanged:number,
 enabled_changes?:[string], changed_pending?:[{module_id:string,fields:[{field:string,applies:string}]}],
 changed_live?:[{module_id:string,fields:[string]}],
preview?:true, restart_required?:[string],
capability_warnings?:[string]}`. Empty optional arrays and false `preview` are
omitted. `unchanged` is a count, not a list. `--dry-run` previews what a rescan
would change and applies nothing. Extra result fields from a newer daemon are
retained without changing this envelope.

`changed_live` names health and drain timeout edits that rescan applies without
restarting the module. A module can appear in both `changed_live` and
`changed_pending_reload` if it also has a launch-spec edit. Neither is counted
as unchanged.

`changed_pending` names module-entry values read but not applied by rescan.
Such entries are not counted as unchanged. `supervisor.list` entries (also
returned as `module` by `module status --json`) optionally carry
`pending:[{field:string,applies:string,value:JSON}]` with the configured values.
Empty pending arrays are omitted. A dry run does not stage status values.
Activation boundaries are `next_supervision` (daemon restart or remove/re-add,
not a child respawn), `daemon_restart`, and `config_gate` (the configuration
approval system must accept and activate the module entry; rescan alone cannot
do so). A successful rescan normally applies `drain_timeout_ms` without a
pending row. A swap already in progress keeps its original budget, and the
field can appear as `with_next_launch_or_health_change` until the swap finishes.
Older daemons can also report this value for drain-only edits outside a swap.

### `ck.module.release/v1`

`module release <module>`: `{schema, op:"supervisor.ack", module_id:string,
applied:boolean, state:string, daemon:string, module:Module|{}}`. This is the
same acknowledgement enrichment as the exempt actions, but with a schema.

### `ck.routes/v1`

`routes [<module>]`: `{schema, op:"supervisor.routes", modules:[route_module]}`.
Each `route_module` is `{module_id:string,routes:[route]}`. A `route` is
`{consumer:{kind:"reserved",module_id:string}|{kind:"direct",connection_id:number},
age_ms:number,draining:boolean,drain_reason?:string,
opener?:{connection_id:number,transport:"local"|"tcp",pid?:number,command?:string}}`.
The optional `opener` describes the connection independently of the consumer's
kind. TCP openers do not carry a PID or command. The plain view shows the
available information in the `opener` column, for example
`local pid 4821 (session-worker)`.

### `ck.catalog/v1`

`catalog [<module>]`: `{schema, entries:[catalog_entry]}`. The optional module
argument filters entries; a missing named module prints an empty entries
array and exits nonzero. These are wire-registration records, not the
supervisor roster: identity/version/protocol, operations, routing readiness,
capabilities, signals and role declarations are retained when supplied.

### `ck.provenance/v1`

`provenance <module>`: `{schema, op:"supervisor.provenance", daemon,
modules:[module_provenance]}`. Daemon-observed process, running-image evidence,
and module-declared build/provenance retain their tagged wire objects and
unavailable reasons; absence is not converted into invented build strings.

### `ck.daemon/v1`

`daemon`: `{schema, op:"server.describe", protocol_ver:number, subc_ops:[string],
capabilities:[string], connected_clients:number, counters?:JSON,
build_git_sha?:string, build_lock_digest?:string,
capability_requirements?:[{consumer:string, capability:string,
need:"required"|"optional", verdict:"provided"|"pending"|"never_provided",
episode_seq:number, config_satisfiable:boolean, runtime_available:boolean,
detail:string}], machine_id?:string,
operator_prompt?:{state:string, reason?:string, message:string}}`.
`operator_prompt` is described in
[`server.describe`](control-plane.md#can-the-person-confirm-here). Unlike plain text, this does not add the PID/version read from the connection
file. Like piped ck, it omits **`config_path`**; other fields are retained.

### `ck.daemon.triage/v1`

`daemon triage`: `{schema, run_dir:string, start_lock:{candidates:[object]},
connection_file:object, process_liveness:object, log_tail:object,
verdict:{status:"daemon-appears-down"|"daemon-state-ambiguous"|"daemon-appears-live",
reason:string}}`. The nested objects have these shapes:

- Each `start_lock.candidates` item is one of:
  - `{path:string,status:"present",size_bytes:number,mtime:object}`;
  - `{path:string,status:"absent",finding:"start-lock absent"}`;
  - `{path:string,status:"skipped",skipped:string}`.
- `connection_file` is `{candidates:[object],status:"absent-or-unusable"}`
  when no connection file can be selected. Otherwise it is
  `{candidates:[object],selected_path:string,fields:object,port?:JSON,
  daemon_id?:JSON,wire_version?:JSON,pid?:number}`.
  Each candidate is one of:
  - `{path:string,status:"absent",finding:"connection file absent"}`;
  - `{path:string,status:"skipped",skipped:string}` when file metadata cannot
    be read, or the same fields plus `size_bytes:number` and `mtime:object`
    when the file's contents cannot be read;
  - `{path:string,status:"present",size_bytes:number,mtime:object,
    json:"invalid",finding:string}`;
  - `{path:string,status:"present",size_bytes:number,mtime:object,
    json:"valid",fields:object}`.
  Both the selected file's `fields` and a valid candidate's `fields` are
  `{port:{present:boolean,value:JSON},daemon_id:{present:boolean},
  wire_version:{present:boolean}}`. The selected file's outer `port`,
  `daemon_id` and `wire_version` retain their reported JSON values, except
  that a byte-array `daemon_id` becomes a hex string. `pid` is included only
  when it is an unsigned integer.
- Each `mtime` above is `{status:"known",age_seconds:number}` or
  `{status:"skipped",skipped:string}`.
- `process_liveness` is `{status:"skipped",skipped:string}` when no PID is
  available, or one of `{pid:number,status:"skipped",skipped:string}`,
  `{pid:number,status:"dead",executable:{status:"not-running"}}`, and
  `{pid:number,status:"live",executable:{status:"match"|"mismatch",
  observed:string,expected:string}}`.
- `log_tail` is one of `{path:string,status:"absent",finding:"log absent"}`,
  `{path:string,status:"empty",finding:"log empty"}`,
  `{path:string,status:"skipped",skipped:string}`, and
  `{path:string,status:"present",modified_at_ms?:number,lines:[string],
  tail_lines:number,summary:string}`.

Connection-file secrets are never included. The report may be printed
successfully even when the command exits nonzero to reflect a down or ambiguous
daemon.

### `ck.doctor.report/v1`

`doctor --json` without `--stream` or `--issue` prints one object with these
fields:

| Field | Type and meaning |
| --- | --- |
| `schema` | `"ck.doctor.report/v1"` |
| `ok` | boolean; true if the final findings contain no `error` |
| `daemon_answered` | boolean; whether the daemon answered the `server.describe` identity request within its deadline in the final pass |
| `connection_override` | string or null; the path from `--subc` or `SUBC_CONNECTION_FILE`, if supplied |
| `findings` | array of `{id:string, layer:string, severity:"error"\|"warning"\|"info", owner:string, summary:string, evidence, detail?:string, commands?:[string]}`; `evidence` is an object for `ck`'s own findings and the module's `[{name,kind,value}]` array for a module check's findings. `detail` and `commands` are explained below |
| `offer` | `{window_id:string, command:string}` or null; `command` is `ck upgrade --undo`; an override suppresses the offer, and so does a part that explains its own trouble (see below) |
| `report` | `{path:string, sanitized:false}` when the full report was written, otherwise null |
| `fix` | null without `--fix`, otherwise `{result, skipped, findings_before:[Finding], module_fixes:[…]}` |

`fix.result` is a `ck.window.result/v1` revert result, including on refusal,
or null if no revert was attempted. `fix.skipped` is null when the revert ran,
otherwise `"nothing_to_fix"`, `"manager_observation_overdue"` or `"interrupted"`.
`findings_before` holds the first pass; `findings` repeats it if there was no
second pass.

The parts' own repairs come before the undo of an update. `ck` offers them first,
checks everything again if one of them ran, and offers the undo only if a part that
was well before the update still fails. A part is no reason for that undo, and its
`window.unhealthy_update` finding is then only `info`, when its own error finding:

- has a `safe` or `risky` fix, whether the person accepts it, declines it or it fails, or
- names a cause in the group `disk`, `vault_locked` or `sign_in` and none in `update`.

The same goes for a part that needs the vault while `vault.locked` is reported, and
for one that was repaired in this run. `offer` follows the same rule without
`--fix`. Only an update that stopped halfway is undone first. Then the repairs are
skipped with `revert_first`.

A part's repair row in `fix.module_fixes` has a `result` when the repair was
attempted. Beside `outcome`, `code` and `evidence`, the result can include the
part's own `part_sentence` (a string of up to 600 characters). It is absent if
the part didn't send one. Show it as text for the person, including when a
repair fails. Don't include it in logs or in a filed issue.

A module check's finding of any severity can carry two more fields, each absent
when the module sent none. `detail` is the module's longer explanation: up to
1,000 characters, with `\n` between lines. `commands` holds one to four commands
the module suggests to the person. They are for a person to read and type.
Nobody approved them, so a reader must never run them or offer to run them. Show
`detail` as the module's text: in a terminal, indent every line of it, including
the pieces of a wrapped line. The plain text of `ck doctor` shows both for an
`error`, and for a `warning` or `info` only with `--verbose`.

A finding can carry `causes` beside `summary` in either pass.
`module_setting_invalid` and `module_setting_unknown` can include `setting`
(a name): the setting's JSON pointer, not its value.
`service_port_in_use` includes the configured `port` (a count). The check
does not identify the program holding it, so it leaves `program` out.

The update causes `update_undo_interrupted`, `update_undo_running`,
`update_undo_unconfirmed`, `update_running`, `update_interrupted`,
`update_module_unhealthy`, `update_closed_low_space`, and `update_cleanup_blocked`
can include `parts` (display names with a total) and `at` (the recorded finish
time, or the begin time, in Unix milliseconds). They do not carry the display
`title` as a cause value; the finding still has it in `evidence`.

`account.deletion_pending` (when present) comes first in `findings`, then
`service.copied_computer` or `service.replaced_computer`, then `vault.locked`. The other findings are grouped by `install`, `service`, `daemon`, `disk`, `window`, then
`module`, with worst severity first within a layer. The owner is `ck`, except
for findings about an identified module, where it is that module's id. Evidence
uses the following fields (`?` here denotes an optional key):

| Finding id | Evidence fields |
| --- | --- |
| `install.binary_missing` | `binary:string`, `path:string`, `component?:string` (the `ck setup` name that puts the program back) |
| `install.binary_changed` | `binary:string`, `path:string`, `component:string` |
| `install.signature_invalid` | `binary:string`, `path:string` |
| `install.old_layout` | `path:string` (the legacy `ck` binary) |
| `install.macos_too_old` | `version:string` (what this Mac has), `oldest:string` (the oldest macOS that CortexKit supports), `hint:string` (what the person can do); `severity` is `warning` and there is never a `fix`. Absent when the version can't be read |
| `install.versions` | `binaries:{[name:string]:string}`; version `"unknown"` when a row has no version |
| `service.not_loaded`, `service.not_running`, `service.stale_marker`, `service.unknown` | `manager:Manager`, `marker:Marker`, `recorded_pid:number\|null`, `message:string\|null`; when the configured port is taken, `service.not_loaded` and `service.not_running` also have `port:number` and `port_in_use:string` (the plain explanation) |
| `service.stopped` | `manager:Manager`, `marker:Marker`, `recorded_pid:number\|null`, `message:null`, `start_blocked_by?:{id:string,window_id:string}` |
| `service.operator_prompt` | `state:string`, `reason:string\|null`, `command:string\|null`: "Verify it's you" isn't set up on this Linux computer or another known problem keeps it from working. State and reason are those of [`server.describe`](control-plane.md#can-the-person-confirm-here). A missing or outdated rule is `info` and names `ck setup operator-prompt`. A missing password now has its own finding and is no longer reported under this id |
| `account.password_missing` | `state:"password_missing"`, `reason:null`, `command:string` (`sudo passwd <account>`); `severity` is `info` (`layer` `service`, `owner` `ck`). The Linux account has no usable password. Absent when the password state is unknown. If the rule is also missing, both findings appear, with the password first |
| `service.program_protection` | `alfonso:boolean`, `command:string` (`ck setup operator-prompt`); `severity` is `warning` (`layer` `service`). Other programs of the same account may look into a running one on this Linux computer (`kernel.yama.ptrace_scope` is 0), so the vault gives its keys to no command. `alfonso` says whether Alfonso is installed, whose window then stays empty. Agent Foundational Toolkit finds the same fault with the setup step `aft.saved_keys`; while this finding is there, that one is left out. Absent on a kernel without the setting |
| `service.no_safety_level` | `reason:"never_set"\|"refused"`, `command:string`; `severity` is `warning` (`layer` `service`). `never_set`: no level was ever set here, and the settings match none. `refused`: the service answers no question about settings from this account (`owner_required`), so none can be set. Absent when the service is too old or too slow to say |
| `account.deletion_pending` | `execute_after_ms:number` (Unix milliseconds), `when:string` (local day, date and clock time), `command:string` (`ck account delete --cancel`); `severity` is `warning` (`layer` `service`, `owner` `ck`), and it comes first in `findings` and counts as needing attention. Present only while the installed `ck-account status --json` reports `deletion` with `state:"pending"` and an integer `execute_after_ms`; any other state, missing value, failure or 4-second timeout adds nothing. Never included in problem reports (`--issue` titles, bodies, saved files and stdout, or the `--report` file) |
| `vault.locked` | `locked:string` (the vault's own health metric: `password_needed`, `key_missing`, `key_store_unavailable`, or a word `ck` does not know yet), `command?:string` (`ck auth unlock`, only for `password_needed`); `severity` is `error` (`layer` `service`, `owner` `ck`) and there is never a `fix`. For a reason other than `password_needed`, the finding uses the vault's own `summary`, if present. While the finding is present, the plain text leaves out the health of modules that wait for the vault; this document, the stream and `--verbose` keep it |
| `service.copied_computer`, `service.replaced_computer` | `code:string` (`copied_computer` or `replaced_computer`), `command:string` (`ck machine`); `severity` is `error` (`layer` `service`, `owner` `ck`) and there is never a `fix`. CortexKit was copied from another computer, or another computer took this one's place, and nothing runs until the person has answered. It comes before `vault.locked` and has the service's own cause. The stopped modules have no findings of their own then, and `offer` is null |
| `network.inspected` | `hint:string` (what the person should know or can do), `reason:string` (the technical reason): a program on this computer or in its network inspects encrypted connections. Present only when `ck`'s own request to `cortexkit.io` fails because nobody on the built-in list signed the certificate. `ck` then asks once more with this computer's own certificate list. If that request gets an answer, `severity` is `info`: CortexKit works there. If the issuer isn't on that list either, or the system didn't give the list within three seconds, `severity` is `warning`: CortexKit can't connect. `layer` is `service` and `owner` is `ck`. A missing or slow network, or any other failure, adds nothing. The stream puts the hint after the finding's `sentence` |
| `network.proxy_failed` | `hint:string` (what the person can do), `reason:string` (the technical reason, with a code such as `proxy_no_answer`, `proxy_refused` or `proxy_sign_in_required`), `proxy:string` (its address, never with name or password), `set_in:string` (the variable's name, such as `HTTPS_PROXY`, `cortexkit_settings` for the setting `proxy`, or `computer_settings` for the network settings of macOS or Windows): a proxy is set, and `ck`'s own request to `cortexkit.io` couldn't get through it. `severity` is `error`, `layer` is `service` and `owner` is `ck`. A proxy that works adds nothing, and so does a failure behind it. The stream puts the hint after the finding's `sentence` |
| `network.proxy_only_here` | `hint:string` (what the person can do), `proxy:string` (its address, never with name or password), `set_in:string` (the variable's name), `command?:string` (`ck setup`, only if setup can save this proxy): `ck` has a proxy from a variable of its terminal, and neither CortexKit's setting `proxy` nor the network settings of macOS or Windows name one, so the parts that the service starts go direct. `severity` is `warning`, `layer` is `service` and `owner` is `ck`. It doesn't come beside `network.proxy_failed`. Doctor can't see whether the service got the variable in another way. The stream puts the hint after the finding's `sentence` |
| `network.proxy_unusable` | `hint:string`: the setting `proxy` in `daemon.jsonc` has a value that can't be used. `summary` names the file, the place in it and the reason, never the value. `ck` reads the file itself, so this comes also while the service doesn't run. `severity` is `warning`, `layer` is `service` and `owner` is `ck` |
| `network.proxy_script` | `hint:string`, `reason:string` (the technical reason): the network settings of macOS or Windows have no proxy, only a script (PAC) or automatic detection that would choose one, and `ck`'s own direct request to `cortexkit.io` failed. CortexKit doesn't run such scripts. `severity` is `warning`, `layer` is `service` and `owner` is `ck`. Windows has the automatic detection switched on from the start, so there it can also mean that there is no network. If the direct request works, nothing is added |
| `daemon.not_running`, `daemon.unreachable` | `manager:Manager`, `manager_error:string\|null`, `recorded_pid:number\|null`, `process_entry:{pid:number,start_time_ms:number\|null}\|null`, `connection_pid_hint:number\|null`, `override_path:string\|null`; the connection pid is a hint, not an identity |
| `daemon.resources`, `daemon.cpu_high` | `cpu_ms:number\|null`, `elapsed_ms:number\|null`, `cores:number\|null`, `memory_bytes:number\|null`, `memory_kind:MemoryKind\|null`, `reason:string\|null`; `reason` is set when resources were not measured |
| `disk.low_space` | `path:string`, `free_bytes:number`, `total_bytes:number` |
| `disk.folder_permissions` | `path:string`, `mode:number` (Unix permission bits) |
| `permissions.not_checked_on_windows` | `{}` (in the `disk` layer) |
| `window.interrupted`, `window.revert_interrupted`, `window.reverting`, `window.update_in_progress` | `window_id:string`, `title:string`, `state:string`, `began_ms:number`, `step_count:number`, `unfinished_index:number\|null` (one-based), `steps:[{action:string,target:string}]`, `owner_liveness:"alive"\|"gone"\|"unreadable"\|null` |
| `window.unreadable` | `window_id:string` (`"windows"` for a top-level scan failure), `error:string` |
| `window.unhealthy_update` | `window_id:string`, `title:string`, `module:string`, `first_unhealthy_ms:number`: since the update, this module doesn't run or reports a failure, and as far as the update's record says, that wasn't so before. A module that is only degraded, or well again, adds nothing |
| `window.closed_low_space` | `window_id:string`, `title:string`, `closed_ms:number` |
| `window.low_space_blocked` | `window_id:string`, `title:string`, `free_bytes:number` |
| `window.sweep_failed` | `error:string` |
| `module.daemon_unavailable` | `tails:[Tail]` (previews from local logs, empty with a connection override) |
| `module.stopped_by_operator` | `state:string`, `enabled:false`, `configured_enabled:true`, `tail:Tail` |
| `module.crash_loop` | `restart_count:number`, `max_restarts:number\|null`, `restart_window_secs:number`, `lifetime_restarts:number\|null`, `exits:[ExitRecord]`, `tail:Tail` |
| `module.admission_refused` | `reason:string`, `tail:Tail` |
| `module.failed`, `module.unresponsive`, `module.starting`, `module.restarting`, `module.draining`, `module.unknown_state` | `state:string`, `tail:Tail`; `module.restarting` and `module.draining` also have `remedy:string` (the command that helps) and are a `warning` when the module is stuck and nothing else reports it |
| `module.unhealthy`, `module.degraded` | `state:string`, `health:string`, `last_probe_ms:number`, `detail:string\|null`, `consecutive_failures:number\|null`, `last_action:JSON`, `tail:Tail` |
| `module.not_serving` | `state:string`, `last_exit:ExitRecord\|null`, `tail:Tail` |
| `module.not_recognized` | `remedy:string\|null` (the `ck setup` command that installs the module again, null on a computer with development builds), `module_version:string\|null`, `program:string\|null` (the configured program), `program_sha256:string\|null` (that file's hash when the doctor ran), `recorded_sha256:string\|null` (the hash in its placement record) |
| `module.config_view_problem` | the entry of `view_problems` in the [declaration receipt](module-surface.md#2-start-up) |
| `module.config_view_problems_partial` | `more_view_problems:number` (how many problems of this module don't fit in the report) |
| `module.project_setting_unused` | one note of `setting_notes` in [`config.status`](control-plane.md#module-settings) with `layer:"project"`: a piece of a project's settings file that this computer doesn't use. A `warning` when it holds a limit, otherwise `info`; at most 10 for each module |
| `module.project_settings_unused_partial` | `more_unused_lines:number` (how many more there are for this module) |
| `module.config_project_scan_incomplete` | `modules:[string]` (ids of the modules whose project settings could not all be checked). One finding for the computer, with the owner `ck` |
| `<layer>.timed_out`, `<layer>.check_failed` | `check:string`, `module:string\|null`, `message:string` |

Doctor reports a refused user setting once, not once for every project that
inherits it. A project view is left out when it repeats the user view's refusal
for the same file and setting, or for the same setting when neither view names
a file. Refusals from different project files are reported separately.

`Manager` is `running`, `loaded`, `not_loaded` or `unknown`. `Marker` is
`present`, `absent`, `stale` or `unknown`. `MemoryKind` is `phys_footprint`,
`resident_set` or `windows_working_set`. An `ExitRecord` is
`{at_ms:number, code:number|null, signal:number|null, kind:string|null}`.

`--report <file>` adds `log_tails:[Tail]` to the same document in an owner-only,
unsanitized file. The report path names the actual file; an occupied name is
never replaced and can acquire a numbered suffix. This file holds unsanitized
log lines of the modules, which can contain names of folders and projects
(and file paths). A `Tail` is
`{module:string, source:"stderr_tail"|"log_file", status:string,
reason:string|null, dropped_lines:number|null, truncated:boolean, entries:[TailEntry]}`.
Finding previews have at most five log lines per module. Full `stderr_tail`
tails are bounded to 20 lines per module and share a 64 KiB daemon request
budget; each supervised module also gets one `log_file` `Tail` for its own log
folder (`<data home>/cortexkit/<module>/logs`), read with the same `log_reader`
as `ck module logs` so dated segments, rotated files, harness lanes and the
shared line grammars merge the same way. Without a daemon, `log_tails` holds
the offline local `log_file` records only. With a connection override
(`--subc` or `SUBC_CONNECTION_FILE`), online `log_file` records have status
`not_read` because local files need not belong to that daemon.

Full `log_file` records hold at most 20 lines and at most 8,000 bytes of line
text per module, dropping the oldest lines first. Each file is read from a
tail window of up to 8,000 bytes at its end, within a 4 MiB cap on total file
bytes read per module, newest segments first. Reads run in parallel on their
own local workers within the pass's module cutoff (3 seconds per module
budget by default). Unfinished reads after the deadline get status `not_read`;
a slow or unreadable log never adds a finding or delays the pass past its
budget. Only regular files directly inside the module's non-symlink `logs`
folder are opened without following symlinks; symlinked files and folders
are refused.

A daemon-observed module failure yields an error finding with ID
`module.observed_unhealthy`. The summary gives the reason in plain words and
`evidence.observed` carries the observation, including its reason code and counts.
`evidence.remedy` is there when the module is stuck and only `ck stack restart`
helps: it isn't ready and has no process, or its stop takes longer than its own
limit plus 35 seconds.

Summaries of module findings use the name that people know. The id is in `owner`.

- Stderr tail statuses: `captured`, `incomplete`, `not_captured`, `unknown`,
  `request_failed`, `request_timed_out`. The reason carries the daemon's capture
  reason, an unknown tag or a request error when applicable. `dropped_lines`
  comes from the daemon and is null without a reply. The record's `truncated`
  is false; a line can carry its own truncation flag.
- Local log statuses: `read`, `absent`, `unreadable`, `not_read`. `absent`
  means no log source existed, including a folder holding only symlinks.
  `not_read` means the deadline left the module unread or a connection
  override skipped local files; its reason says which. Otherwise `reason`
  is null or a non-fatal partial-read warning when other files were read,
  and `dropped_lines` is null. `truncated: true` on a `read` record indicates
  that the byte or line window cut the local reading short (oldest lines
  dropped first); a file larger than its read window still has status `read`.
  An empty successful read (`read` with no entries) is distinct from a failed
  or absent one.
- `TailEntry` is `{kind:"line", text:string, at_ms?:number, truncated:boolean}`,
  `{kind:"process_start"}` or `{kind:"unknown"}`. Local log text retains its
  original timestamp, with no separate `at_ms` and with `truncated:false` on
  the line itself.

| Exit code | Meaning |
| --- | --- |
| `0` | No error finding in the final pass. |
| `1` | An error finding, a revert that stopped part way, a fix skipped because the manager observation outlived its deadline, or a report write failure. |
| `2` | A usage error, `--force` outside the fix stream, `--fix` with an override, a refused report path, or a revert refused before any change (including declined or unavailable approval). |

The JSON document is printed on exit `0`, exit `1`, and exit `2` for a revert
refusal. A pre-check refusal doesn't print a JSON document. For a completed
diagnostic run stderr is empty, except when the report could not be written:
stderr names the error and path, stdout still contains only the JSON document
with `report:null`, and the truncated file is left in place.

### `ck.doctor.event/v1`

Use the installed `ck` executable for the doctor streams. On Windows, try
`%LOCALAPPDATA%\cortexkit\cmd\ck.exe`. On macOS and Linux, try
`$XDG_DATA_HOME/cortexkit/cmd/ck` if the app has a nonempty `XDG_DATA_HOME`.
Without one, take the data folder that the definition of the installed service
names (`ServiceHomes::installed` in the `subc-transport` crate), or
`~/.local/share/cortexkit/cmd/ck` if it names none. Fall back to `bin/ck` (`bin/ck.exe`
on Windows) in that same data root for older installs. Do not search `PATH`.
On Windows, an app starts `ck` without a console window.

| Mode | Invocation | Additional options |
| --- | --- | --- |
| check | `ck doctor --json --stream` | `--from <file>`, `--evidence` |
| full | `ck doctor --full --json --stream --module <id>` | `--evidence`, `--parent-window <handle>` |
| fix | `ck doctor --fix --json --stream --only <key>@<digest>[,<key>@<digest>...]` | `--force`, `--evidence`, `--parent-window <handle>` |
| agent | `ck doctor --agent --stream` | `--from <file>`, `--parent-window <handle>` |
| issue preview | `ck doctor --issue --json --preview` | `--words-stdin` |
| issue submit | `ck doctor --issue --json --stream --submit <digest>` | `--parent-window <handle>` |

The additional options are accepted only where listed. `--module` is only for
the full stream. `--stream` rejects `--report`, `--verbose`, `--forget`, and
`--subc`. A connection override refuses full checks, fixes and issue commands.
Full streams, issue preview and issue submit are refused under `ckni` (the
non-interactive executable name). The agent stream also refuses `ckni`,
`SUBC_CONNECTION_FILE`, or `CK_RESCUE_SESSION`, though it needs no terminal.
`--parent-window` takes a decimal Windows owner-window handle for the system
confirmation dialog. It is ignored on other platforms.

Each stdout line is a flushed UTF-8 JSON object ending in LF, with
`schema:"ck.doctor.event/v1"`, `seq` (starting at 1, counting every line), and
`type`. Ignore unknown types and fields. Diagnostics on stderr are not part of
this contract. A stream begins with `start` and finishes with `end`, whose
`exit_code` equals the process exit code. If `ck` stops without `end`, the
outcome is unknown. A refusal before a stream mode starts emits exactly
`start {mode,from:null}` (`mode` may be null; see the full check exception below),
`error {code,sentence}`, and `end {exit_code:2}`. Exit 2 with empty stdout on a stream invocation identifies
an older `ck` that doesn't support the stream. An `error` reports a one-line
`sentence` and may include a `code` or, for agent errors, a `retry` boolean.
Display sentences as plain text, not Markdown. Sentences are at most 500
characters; truncation ends with `…`.

Causes stand inside finding objects and `issue_result.failed` rows, or at the top level of `error`, `fix_skipped`, `fix_result`, `signin_failed`, `signin_needed` with a refusal sentence, `group_end` whose `outcome` isn't `checked`, `confirm_result` whose `outcome` isn't `approved`, and `started_again` whose `ok` is false.

| Mode | Exit `0` | Exit `1` | Exit `2` |
| --- | --- | --- | --- |
| check | No error finding | An error finding | Refusal |
| full | No error finding and no restart failure | An error finding or the part did not start again | Refusal, confirmation declined, unavailable or cancelled, or a cancelled check |
| fix | All planned fixes `fixed` and no error in the check after | A fix `refused`, `failed`, `changed` or `no_result`, or an error finding after | Refusal, every key skipped, or confirmation declined, unavailable or cancelled |
| agent | Stdin closed or consent declined | Talk failed (for example, setup failed, sign-in unavailable, or Pi exited unexpectedly) | Refusal |
| issue preview | Preview printed | Not used | Refusal; nothing on stdout |
| issue submit | Every target filed | A filing failed | Refusal, report changed, or confirmation declined, unavailable or cancelled |

Check does not read stdin. Issue preview reads stdin only with `--words-stdin`.
A check only reads state, so an app can stop it by ending the process; no `end`
is written in that case.

#### Check events

| Type | Fields and meaning |
| --- | --- |
| `start` | `mode:"check"`, `run_id`, `started_ms`, `computer` (local computer name or null if unavailable), `groups:[{id,title}]` in drawing order, `from:null\|{module}` |
| `group_start` | `group` |
| `finding` | `group`, `finding:{key,id,owner,section,severity,sentence,next:[{label,command}],fix,explains_from}`; `finding.evidence` is present only with `--evidence`; `finding.detail` (string) and `finding.commands` (array of strings) are present only when the module sent them, for every severity |
| `summary` | `group`, `sentence`; a Fine summary as in plain output. A group may send multiple `summary` events. Keep them in order and do not count them as findings. |
| `group_end` | `group`, `outcome`, `sentence` when the outcome is not `checked` |
| `end` | `counts:{attention,fine,no_checks}`, `ok`, `exit_code`, `from:null\|{module,explained}`; `explained` means a finding had `explains_from:true` |

A refused check, for example with an invalid `--from` file, sends
`start {mode:"check",from:null}`, `error {code,sentence}`, and `end {exit_code:2}`.
Its `start` omits `run_id`, `started_ms`, `computer`, and `groups`. Its `end`
omits `counts`, `ok`, and `from`.

Stack groups are `install`, `service`, `daemon`, `disk`, `update`, and
`modules`, followed by `module:<id>` groups in id order. Module group titles
use the plain names `ck` knows, falling back to the module id when there is no
known title. `--from` moves its module group after `daemon` and starts that
module's check program first.
Group events can interleave; use each event's `group`, not arrival order, to
draw them. A connection override omits the module program groups and reports
the override in `modules`. When the daemon is down, the error falls in `daemon` and
local module program checks still run. Fleet-wide module findings use
`modules`, and per-module diagnostics use `module:<id>`. Stack groups end as
`checked`, `timed_out`, or `failed`; module groups may also end as `no_checks`
or `skipped`. A module's findings arrive together, before any summaries and
`group_end`.

Treat `finding.evidence` as opaque JSON defined by the finding's owner. `ck`'s
own checks produce evidence objects. Findings from a module's check program
carry the module's evidence array, `[{name,kind,value}]`, unchanged. `ck` does
not cap the size of the evidence value or the JSON line when writing the stream.

`key` is `<owner>/<id>`; repetitions are suffixed `~2`, `~3`, and so on, and
every finding with that repeated pair has `fix:null`. `section` is `attention`
for `error` and `warning` and `fine` for `info`. `fix` is null or
`{class,needs_stop,steps,digest}` with a `sha256:` digest. Only `safe` and
`risky` are valid classes in v1. A reader must not offer or submit a fix with an
unknown class. `ck`-owned findings never have a fix in v1.

`detail` and `commands` are those of the [report](#ckdoctorreportv1), complete
and unchanged: `detail` can have several lines and isn't cut at 500 characters.
What stands in `commands` is a module's suggestion for the person to read, so an
app must not run it or offer to run it. `ck` never copies it into `next`. If the
module also names one of these commands as a next step, it stands in both.

A `next` command is advice, not a fix plan. An eligible update finding offers
`ck upgrade --undo` in `next`, not as a fix stream plan. A part that explains its
own trouble is no reason for it, as in the [report](#ckdoctorreportv1). So the stack
groups' findings then arrive only after the checks of the parts that fail since the
update. Titles and sentences
use module display names when available; owners and keys keep module ids.
`explains_from` is true only for findings matching the `--from` module's group
or owner, or for an error that reports an unreachable daemon.

#### Full check events

One module program is checked, in the single group `module:<id>`. Keep the
stdin pipe open while the check should continue; there are no stdin commands.
Closing stdin withdraws a pending question or cancels an active check. A
failed stdout write also cancels the check. If `ck` stopped the part, it ends
the check process and its children before starting the part again, even if it
cannot write any more events. To cancel, close stdin rather than killing `ck`.

| Type | Fields and meaning |
| --- | --- |
| `start` | `mode:"full"`, `module`, `title` (plain display name, falling back to the id), `limit_ms` (time allowed for a full check attempt) |
| `group_start` | `group`, once before the first attempt |
| `phase` | `phase`: `checking`, `stopping`, or `starting`; shows the operation now, and can repeat |
| `confirm_wait` | `prompt`; a Verify it's you question only if the part needs to stop |
| `confirm_result` | Same as fix. Nothing is stopped unless the answer is `approved`. |
| `finding`, `summary`, `group_end` | Same as check, with `cancelled` also possible for `group_end.outcome` |
| `started_again` | `ok`, plus `sentence` and `causes` if false; only when `ck` had a stop to restore |
| `end` | `exit_code` |

Without a stop, the only phase is `checking`. When the first attempt finds it
needs a stop, the course is `checking`, `confirm_wait`, `confirm_result`,
then (only if approved) `stopping`, `checking`, `starting`. Findings and
summaries are from the attempt that counts, not from an initial attempt that
needs a stop. If stdin closes during a stopped check, the last records include
`group_end {outcome:"cancelled"}`, `started_again`, and `end {exit_code:2}`.
At the Locked safety level, the service asks a second question of its own to
authorize the stop. This stream does not show that second question.

A refusal before checking begins uses `start {mode:"full",module:null,title:null,limit_ms:null}`,
`error`, then `end {exit_code:2}`. `unknown_module` means the part is not on
this computer, `no_checks` means it has no check program that can run, and
`module_stopped` means someone already stopped it. A check program that does
not implement the command may reveal `no_checks` only after `checking` begins.

#### Fix events

The fix stream checks again before it offers a plan; that pass does not emit
group or finding lines. Each entry in `--only` supplies the key and plan
digest the app displayed. Duplicate keys are refused. Only the Verify it's you prompt
raised by `ck` authorizes the batch: neither stdin nor `--force` can approve
it. Closing stdin while waiting cancels the prompt. After approval, `ck`
finishes the fixes even if stdin or stdout closes. If a write to stdout
fails during the fixes, `ck` stops emitting events and skips the follow-up check.

| Type | Fields and meaning |
| --- | --- |
| `start` | `mode:"fix"` |
| `fix_skipped` | `key`, `reason` (`gone`, `changed`, `no_fix`, `risky_needs_force`), `sentence`; if no keys remain, end without a prompt |
| `plan` | `fixes:[{key,owner,class,steps,needs_stop}]`; nothing has changed yet |
| `confirm_wait` | `prompt`; one system confirmation for the whole batch. The prompt names up to three selected fixes by their `owner/id` keys, marks forced risky fixes, and gives the remaining count as “and N more”. |
| `confirm_result` | `outcome`: `approved`, `declined`, `cancelled`, or `unavailable`; only explicit approval proceeds |
| `fix_started` | `key`; the digest is checked again before applying |
| `fix_progress` | `key`, `sentence`, and optional integer counts `done` and `of` (both present or both absent); steps appear in order between that key's `fix_started` and `fix_result`. `ck` may drop steps if they come too quickly. |
| `fix_result` | `key`, `outcome` (`fixed`, `refused`, `failed`, `changed`, `no_result`), `sentence`; `changed` means nothing was applied for that key. Optional `part_sentence` is the part's own result text, up to 600 characters, on any outcome. |
| `group_start`, `finding`, `summary`, `group_end` | Same as the check events, with `phase:"after"` |
| `end` | `exit_code` |

The check after a fix has no check `start` or `end` of its own. It sends no
heading order, titles, or counts. Reuse the headings and their order from the
preceding check.

#### Agent commands and events

Write one JSON object per stdin line, at most 64 KiB. Malformed, oversized,
unknown, or out-of-state commands emit `error` with `code:"bad_command"` and
do not end the talk. The agent waits for a question; it does not speak first.

| Type | Fields and meaning |
| --- | --- |
| `start` | `mode:"agent"`, `from:null\|{module}` |
| `setup_needed` | `download_bytes` (null when unknown); send `{"type":"setup"}` to install the rescue runtime |
| `setup_progress` | `done_bytes`, `total_bytes`; byte counts are null when unknown |
| `setup_done` | Setup completed |
| `signin_needed` | `providers`, `api_key_providers`, `terminal_command`, optional `sentence`; use a terminal, then restart, or send `{"type":"api_key","provider":"…","key":"…"}` for an advertised API-key provider |
| `signin_done` | `provider` |
| `signin_failed` | `sentence`; the previous login is restored and another `signin_needed` follows |
| `consent_needed` | `provider`, `model`, `bytes`, `text_path`; send `{"type":"consent","accept":true}` to agree or `false` to end without sending the diagnostic text to Pi |
| `ready` | Send `{"type":"ask","text":"…"}` to ask a question |
| `reply_delta` | `answer_id`, `text` (Markdown) |
| `reply_end` | `answer_id`; ends a text segment, not necessarily the whole answer |
| `command_start` | `answer_id`, `id`, `command`, `is_fix` |
| `command_end` | `id`, `exit_code` (null if not reported) |
| `idle` | `answer_id`; ends the answer and another `ask` can be accepted |
| `plan`, `confirm_wait`, `confirm_result`, `fix_skipped`, `fix_started`, `fix_progress`, `fix_result`, `group_start`, `finding`, `summary`, `group_end` | The agent stream forwards these nested-fix events with its own `seq`. It adds `command_id`, which matches `command_start.id` or is null if there is no unique match. The last four describe the check after that fix and carry `phase:"after"`. |
| `end` | `exit_code` |

The API key is written only to the rescue profile's owner-only login file.
It is not passed in arguments or the environment; the key is redacted from
child output. A same-user command can still read the file. `text_path` is an
owner-only regular file (at most 1 MiB) containing the diagnostic context that
`ck` sends with the first question: the rescue prompt, a sanitized summary,
and any untrusted `--from` context. It explains that data read by later
commands is also sent to the provider. Consent is required at each talk start
and again if sign-in changes the provider or model. The file is deleted at
the end of the talk.

An `ask` before `idle` produces `error {code:"busy"}`. Send `{"type":"stop"}`
to abort the answer; late deltas retain that answer's id until `idle`. A
provider refusal emits `idle`, then either `signin_needed` for a sign-in
refusal or an `error` with `retry` followed by `ready`. Stdin close aborts
the answer, resolves nested fixes, stops Pi, removes talk files, then ends.
Stop and stdin close withdraw nested fixes that are still waiting, but an
already-approved nested fix finishes and its results are forwarded before
`end`. Forwarded events are display-only and never substitute for approval.

#### Issue submission events

| Type | Fields and meaning |
| --- | --- |
| `start` | `mode:"issue"` |
| `confirm_wait`, `confirm_result` | One Verify it's you prompt for the whole send set, cancelled if stdin closes while waiting. The prompt names up to three recipients by repository and issue title, then gives the remaining count as “and N more”. |
| `issue_result` | `filed:[{owner,url}]`, `failed:[{owner,sentence}]`, `kept_local:[{owner,sentence}]` from the saved issue preview, `outcome` (`filed`, `partly_filed`, `none_filed`) |
| `end` | `exit_code` |

Submit checks each previewed destination's repository and visibility before
prompting and again after approval. An empty send set, missing or unreadable
snapshot, or changed destination emits `error` and ends with exit 2. Nothing
is filed in those cases. After approval and a successful recheck, `ck` checks
GitHub CLI sign-in and files the exact saved text for each target. The sign-in
state shown in the preview does not authorize filing.

Fix and issue `confirm_wait.prompt` text matches the Verify it's you prompt. Long names
are shortened with an ellipsis to fit the prompt; `plan` and the issue
preview retain their full values.

### `ck.setup.event/v1`

Failures and limitations in Setup and update events can carry `causes`; when
settings protection is off they stand inside `summary.settings_protection`.
`folder_has_unknown_files` can include `folder` (a name): the install folder as
shown to the person, with `~` for the home directory.

```text
ck setup --stream [<component> | --with <component>,<component>] [--dry-run]
         [--first-computer | --add-computer] [--safety-level open|balanced|careful|locked]
         [--parent-window <handle>]
ck setup --choose --stream [--dry-run] [--parent-window <handle>]
ck setup --uninstall --stream [--dry-run] [--parent-window <handle>]
ck setup operator-prompt --stream
```

Run the installed `ck` from [the fixed paths listed for the doctor stream](#ckdoctoreventv1),
not one found on `PATH`. On Windows, start it without a console window. The decimal
`--parent-window` handle is for Windows prompts raised by `ck` itself. Prompts
raised by the daemon or a child program are not parented in v1. Other systems
ignore the handle. A Verify it's you prompt raised by the daemon (such as a settings
approval) or by a child program can appear without a `prompt` line. A reader
must not wait for one before showing progress. The stream refuses `--yes`
(including `-y`), `--verbose`, `--convert`, `share-keys` and `join`, and cannot run as
`ckni` (the non-interactive name above). A safety level can only be chosen for an applying install.

Stdout is UTF-8 JSON Lines: one flushed object with sorted keys and a trailing
LF per event. Each object has `schema: "ck.setup.event/v1"`, `seq` (starting at
1 and increasing by one per line), and `type`. Ignore unknown types and fields.
Stderr is not part of this contract. The first event is `start` (after the
`download` lines, if there are any) and the last is `end`. If `end` is missing, the outcome is unknown. A refusal before setup starts
writes only `start`, `error` and `end`. Exit 2 with empty stdout indicates an
older `ck` without the stream.

| Type | Fields and meaning |
|---|---|
| `download` | `done_bytes` and `total_bytes`. Only from `--bootstrap-desktop`, before `start` and with `seq` 0: how far the download of CortexKit's own `ck` is, at the beginning, at the end, and at most twice a second in between. `done_bytes` goes back to 0 when the download starts again. |
| `start` | `mode` (`install`, `remove`, `upgrade` for [an update](#updates), or `operator_prompt` for [that part alone](#only-what-an-administrator-has-to-allow)), `dry_run`, `log_path`, and `version` (the CortexKit release from the signed index, or null until known). A refusal may have no log path. |
| `plan` | `parts` and `total_download_bytes`. Each row has `component`, `name` (the part's plain name, such as "Credential Vault"), `module_id` (the id `subc.jsonc` and `ck module` use, such as `claustrum`; `subconscious` for the daemon; null when the part has none), `action` (`install`, `update`, `keep`, `configure` or `remove`), `version` (after setup), `from_version` (before setup), `planned` (the terminal's short phrase), `download_bytes`, and `limit` (a sentence or null). Versions are null when absent or unknown. Sent at most once, before `confirm_plan`; in a `--choose` run the `components` question comes first. |
| `part` | `component`, `state` (`waiting`, `working`, `model_download`, `done`, `not_now`, `skipped`, `limited` or `failed`) and `text`. `not_now` means that the person left this part for later: the run is finished as far as it is concerned, and it doesn't change the exit code. Show the `text` of a state you don't know, and count the part as finished when `end` arrives. States `working` and `model_download` also have `done_bytes` and `total_bytes` (null when unknown); updates can repeat a state as bytes move. A `skipped` part can have `reason`, a code (a `limited` `operator_prompt` can have one, too, as described below): `app_needs_newer_system` means that the Alfonso app wasn't installed because this computer's Linux is too old for it (its glibc is older than the one the app needs, or it has none). Everything else is installed, and `end` has exit code 0 and no `installed_app`. The exact cause of a failure is in the log, not the stream. |
| `question` | `id` (unique within the run), `kind`, `title`, `body` (an array of sentences), `choices` (objects with `label`, `detail` as an array of sentences, and `tone`, which is `danger` for destructive choices or null), `selected` (the preselected choice's zero-based index, or the starting cursor index for `components`), and `leave` (the label for leaving, or null if not allowed). Only `components` has `select: "many"`; without `select` the question is single choice. |
| `prompt` | `sentence` announcing a system prompt. The person answers on the computer; no stream command can answer it. When one settings approval covers both Setup's changes and other waiting changes, `other_changes` is an additional array of display lines, one for each of those other changes. Show it with the announcement. |
| `prompt_end` | The last announced prompt was answered or is gone. |
| `secret_needed` | `id`, `kind` (`recovery_words`), `title`, `body` (an array of sentences) and `word_count` (24). |
| `add_computer` | `way`: `code` to start `ck account login --pair --json --new`, or `sign_in` to offer account sign-in instead. Sent once in an applying install when the person chose to add this computer to their others and the Credential Vault, Connected Devices, and CortexKit account are ready. Both ways ask the person to confirm on this computer, so on a Linux computer where nobody can confirm yet, the `operator_prompt` question comes first, and without an administrator's yes this event doesn't come. |
| `notice` | `text`, a notice to keep visible. |
| `summary_note` | `kind` and `text`, with optional `lines` (further sentences shown under that one note). Kinds are `safety_level` (the chosen level's result), `recovery_key` (continue in Sign-ins & keys in the app), `join_computers` (join the other computers in the app), or `text` (just show the sentence). A successful safety result, including one where the settings already matched, has the level's explanatory `lines`; a decline, timeout, unavailable result, or failure does not. On timeout, `text` says that nobody answered. Show unknown kinds as text. |
| `nothing_changed` | Nothing was applied: the person declined the plan, left the checklist, or chose the installed set. |
| `stopping` | A stop command was accepted. An `end` with exit 130 follows. |
| `summary` | `settings_path` and `log_path`. Can have `settings_protection`: `{"state": "on"}`, or `{"state": "off", "reason": …}`. `reason` holds at most two sentences for the person. The member is absent when the run didn't end well, or when the service is too old to say. The [samples](../vectors/ck-setup-stream-v1/README.md) named `protection-*` show it; the service in most other samples can't say. |
| `error` | `code`, `sentence` and `retry` (whether running the same command later can succeed). An error from `--bootstrap-desktop` also has optional `detail`, the technical diagnostic as one line of at most 1,000 characters with control characters removed. It may name paths and URLs; URL user info and query strings are removed. Other error lines omit this additive member. |
| `end` | `exit_code`, the process exit code. After a successful setup that the small downloaded Alfonso started (`--bootstrap-desktop`), also `installed_app` when the regular app is in place. A first install names the app it placed; a [continued one](#continuing-on-an-existing-installation) also names an app that was already there, but none that it had to leave at another version because Alfonso was open: `{"app": "alfonso-desktop", "version": "…", "index_pair_sha256": "…"}`. Pass `index_pair_sha256` to [`ck app open --after-setup`](#ckappopen_after_setupv1). No other run has this member. |

On an installed computer, `plan` can include `opening`, an array of lines for
the first page. It says what's still open and what Setup plans to change, or
that Setup will only check what's installed. The `confirm_plan` choice at index
0 is labeled **Continue** on that computer. Setup can ask this question even
when it doesn't need to change any parts, if something is still open. The
stream does not list the Alfonso desktop app as missing. A vault that needs
its password ends the run with `vault_locked` before a plan is shown. A kept
`account` part has an ordinary `keep` row and a `done` result; it counts even
though it is a command, not a running module.

Setup does not start the account program for the application or wait for it.
Released CortexKit account versions before 0.1.12 always give `way: "sign_in"`.
If an `add_computer` event doesn't arrive, a required part wasn't ready, the
person didn't choose to add this computer, or nobody can confirm on it yet. The `join_computers` summary note
still comes when Setup offers to join. Skip it if the computer has already been
added. The account program's code is never in the Setup stream.

A part that is installed but doesn't answer its health check or reports a
failure still ends with `state: "done"` and `text: "installed"`. That event also
has `running` (`false` when it didn't answer, `true` when it reported a problem)
and `sentence` (the problem in plain words). Setup repeats the sentence in a
`summary_note` so clients that don't know the new fields can still display it. When
there are any such parts, `end` also has `installed_with_problems`, an array
of objects with `component`, `running`, and `sentence`. These parts don't
change the exit code.

When a part's installation fails and Setup takes its changes back, the part
ends with `state: "failed"` and the plain sentence in `text`. Setup repeats it
in a `summary_note`. `end.failed_parts` is present when there are such failures,
with `component`, `kept` (whether an existing installation of the part was kept),
and `sentence` for each one. These part failures don't change the exit code.
If the part was already approved and only its remaining steps fail, it keeps
its approved program and entry and is reported in `installed_with_problems`
instead. The log still gives the exact technical cause.

A `summary` can include `unlock_after_restart: true` when the kept Credential
Vault says it needs its password after the computer restarts. An absent member
doesn't establish whether the vault will ask. See `resume-open-points` in the
[samples](../vectors/ck-setup-stream-v1/README.md).
If the plan had no known changes but Setup's checks put back a permission or
repaired messaging, `summary` has `repairs_found`, one sentence saying what
changed. See `resume-check-restored-grant` in the same samples.

A full run leaves an uninstalled Local AI Engine out of `plan` if Setup already
found that the listed version cannot use this computer's graphics hardware and
NVIDIA driver presence hasn't changed. Such a run doesn't ask
`search_unavailable`. Choosing the part in `components` or naming it on the
command line tries it again.

An applying Setup run can end with one `summary_note` of kind `newer_parts_available`.
It means the online release list named a newer version of one or more parts
just installed for this computer. Show its text; Setup does not install the new
versions. An unavailable list is not an error and adds no row. This is additive
within `ck.setup.event/v1`.

A `summary_note` of kind `settings_approval_waiting` counts changes to
CortexKit's settings that Setup left for separate approval. Setup didn't ask
about them and they didn't hold up its work.

When Setup turns Settings protection on after the safety-level question, the
`safety_level` summary note uses the protected level's explanation, not the
one shown before protection was on.

The v1 question kinds are `confirm_plan`, `computer`, `safety_level`,
`search_models`, `speech_models`, `search_unavailable`, `operator_prompt` and `components`. Draw an unrecognized question using
its title, body and choices. A kind helps a reader choose how to draw the
question; only choice indexes say which answers were picked. Except for the
opt-in `every_setting` diagnostics and setting names that have no display title
in `other_changes`, the stream's texts are written for a person
in the app and name no command, flag, raw setting or terminal; the member `command` of
the part `operator_prompt` is no text. Only a vault that
needs a password sends the person to a terminal, because the stream never takes
that password. Titles and choice
labels are at most 80 characters. Sentences are plain text, at most 500
characters; truncation ends in `…`.

Not offered in released programs yet: on a first bare Setup, if OpenCode or Pi
is found, Setup asks a `choice` question with `kind: "use"` before the plan.
It names only the apps it finds. In Alfonso Setup the choices are `Yes` and
`Not now` (preselected); otherwise they are `With Alfonso.`, `In my own OpenCode
and Pi.` (or just the app found) and `Both`, with `With Alfonso.` preselected. A client that doesn't handle
the new kind can use the selected index. `ck setup --for alfonso|own-apps|both`
supplies the answer without the question. Use it without `--choose`,
`--with`, a named part or `--uninstall`. `--for both` can add the rest later;
`--for own-apps` does not remove anything from a full installation.

A small installation can also get a `choice` question with
`kind: "search_by_meaning"` before the plan, with the Local AI Engine download
size. Choosing the engine adds it to the plan; `Search for exact words` is
preselected. This does not replace the later `search_models` question.

#### Connecting OpenCode and Pi (not offered in released programs)

At the end of applying bare Setup, if the person chose their own apps or has a
move to continue, the existing stream may include:

| Type | Additional fields |
|---|---|
| `question` | `kind: "connect_move"`, `"connect_search"`, `"connect_project_plugins"`, or `"connect_stop_service"`, using a single `choice` index. `"connect_stop_service"` offers `End it` (0) and `Not now` (1) for the idle OpenCode background service. `"connect_projects"` uses `select: "many"`, `continue: "Continue"`, and a `choices` array of indexes. None are initially selected in that checklist. Unselected project file model choices are not carried over. |
| `connect_waiting` | `apps`, containing the names of the apps Setup is waiting for, and `details`, one line for each of these apps, to show the person. `running` lists the processes Setup found as `{app, pid, folder, kind, busy, stop?, start?}`. `kind` is `window`, `server` (started by the person), `service` (OpenCode's background service), or `unknown`. `busy` is `true`, `false`, or `null` when the service did not say. When available, `stop` and `start` are arrays with the absolute program path followed by its arguments. The reader does not run them. |
| `connect_progress` | `projects`, `chats`, and `messages`; each is a `[done, total]` array or null when the count isn't available. |
| `connect_model_download` | `done_bytes` and `total_bytes`, or null if not yet known. |
| `connect_projects_left` | `projects`, labels of projects whose choices from project settings were not used. |
| `notice` | Also used for waiting for a Settings approval, a local file that changed, a service command that did not work, what stayed in Magic Context's old database, and the result of the switch. |

The [connect samples](../vectors/ck-connect-v1/README.md) show these events.
The stream does not take a search key as input. A project folder shown to a
person is a display label, never a path that an event reader should access.

### `ck.setup.join/v1`

```text
ck setup join --continue --json
```

After the person chooses **Continue** on the add-computer page, this command
confirms the computer in CortexKit account and sets up its message hub. If the
Setup stream is still open, run `ck account devices accept --json` when the person
presses Continue and run this command after Setup's `end`. While Setup or an update is changing
this computer, it answers `refused` with `setup_running`.

The command can be run again without undoing completed steps. On a computer
that was in another account, the account program can show the system's
**Verify it's you** question. The person answers there, not on this stream.
Each line is a flushed UTF-8 JSON object with `schema: "ck.setup.join/v1"`
and `event`. Ignore unknown events and members. The last line is `done` or
`refused`; without either line the outcome is unknown, but an `accepted` line
still counts.

| Event | Members and meaning |
|---|---|
| `accepted` | The press counts. `asks: true` means a question follows; otherwise the member is absent. The command allows up to five minutes for the question in addition to the time for connecting. |
| `confirm` | `for: "earlier_work"`: the account program is showing **Verify it's you** to ask whether this computer's earlier chats, saved keys and permissions should come along into this account. |
| `working` | `sentence`: the message hub is being set up. This can take minutes. |
| `done` | The account program's `account`, `account_name` (display name or null), `works_with` (an array of `{name, connected}`, each with an optional `fingerprint` of 32 hexadecimal digits that tells two computers with the same name apart), and `waits_until_ms` (Unix time in milliseconds or null). `work_stays_apart: true` means the person said no or didn't answer; the computer is still added. Otherwise the member is absent. `hub` has `state` and a `sentence` to show the person. |
| `refused` | `code`, `message` and optional `causes`. Show the message and offer a retry. With `not_in_account`, return to the first page. With `account_update_required`, update CortexKit account before retrying. With `connection_unconfirmed`, the computer is added, but its connections could not yet be confirmed. |

| `hub.state` | Meaning |
|---|---|
| `this_computer` | This is the account's hub and the shared registry is on. |
| `shared` | This computer is on the other computers' message hub. |
| `later` | No other computer is reachable yet, the safety wait hasn't passed, or the other computers are reachable but still need their first hub. The `sentence` says whether this computer retries by itself or needs your help. |
| `question` | A person needs to look before proceeding. `choices` has one or more objects with `to` (the command's computer target) and `name` (the name to show). If there is more than one, let the person choose, then run `ck hub join <to> --stream`. |
| `failed` | The computer is still added. `sentence` says what happened and how to continue. |

Exit codes: 0 for `done`, 4 for `refused`, 3 when the service can't be reached,
and 2 for wrong use. Use `ck setup join` for a terminal session.
The [samples](../vectors/ck-setup-join-v1/README.md) show each outcome.
The service alone uses `--retry` with `--continue --json`: it only checks for a hub and never counts as the press.

### `ck.connect/v1`

`ck connect --json` uses `ck.connect/v1`. `mode: "status"` has `status.apps`,
the pending `step` number if any, and optional move and index counts.
`mode: "report"` has `pages` of `{reason, count}` rows, without chat titles or
folder paths. The write command returns `state`, `step`, `sentence`, `code`
and `exit_code`; `key_left_in` names an old local file when an old copy of a
key remains, `missing_keys` lists reserved vault IDs, not key values, and
`projects_left` lists display labels for project-file choices not brought over.
`left_behind`, when something stayed in Magic Context's old database, is an array
of `{kind, reason?, count}` in Magic Context's own words, for example
`{"kind":"memory","reason":"folder_not_found","count":1}`. It has no titles or
folders. Accept new kinds and reasons. Without `reason`, only the number is known.
`notices`, when present, includes warnings such as a failure to start OpenCode
again. That warning does not change `exit_code`.
Exit 0 means the switch completed or was declined before changing the apps;
2 is usage or not offered; 3 is service unavailable; 4 is a refusal, rollback
or an unconfirmed outcome (check `state` and `code`); 5 means the apps did not
close within `--wait`; 130 means the person stopped the run. `--yes` lets
`ck connect` and `ck disconnect` end an idle OpenCode background service when
CortexKit can start it again. It does not end a window, a server the person
started, or a service that is working or did not say whether it is working.
It never answers a Settings protection approval or accepts project file model choices.

When Setup offers both `search_models` and `speech_models`, it asks about search
first and waits for both answers before starting either download. In
`speech_models`, `Not now` is the last choice, is preselected, and is the answer
if nobody answers. A chosen speech model downloads in the background after any
search downloads. See the `full-install` recording in the
[sample set](../vectors/ck-setup-stream-v1/README.md).

Each `safety_level` choice also has `recommended` (whether Balanced is the
recommended level), `now` (`"current"` for an exact match, `"closest"` for the
closest level to settings that a person changed, or null), `points`, and `every_setting`.
On a computer where nobody has chosen a level yet, `now` is null for every level.
`points` groups the level's plain-language highlights as objects with a module
`name` and an array of `lines`. `every_setting` is the complete, opt-in raw
settings detail for a reader that offers a technical view; `detail` remains the
short level sentence and change count for readers without that view.

The `components` question is a checklist. Each choice has `component` (the part
identifier), `installed` (whether the part is installed), `ticked` (the starting
checkbox state), `locked` (whether the part must stay ticked), `requires` (the
zero-based indexes of its offered direct dependencies), and `download_bytes`
(null if installed or the size is unknown, 0 if an interrupted run has already
fetched it). The starting ticks include all
installed parts and every offered dependency they need, directly or indirectly.
`selected` is where the cursor starts: the first unlocked row, or 0 when all
rows are locked. It does not indicate which rows are ticked.

Remote Builds (`motor`) and Chat Bots (`wernicke`) are optional. Both start
unticked unless installed. Their checklist rows describe what they do in
`detail`. The `plan.parts` array doesn't list an optional part merely because
it is available. If an optional part is in the plan, its row includes
`optional: true`. Other rows omit the field.

Adding a removed part back installs and starts it again.

**The last part, `operator_prompt`** (Linux, and on Windows for PowerShell 7, as described at the end). When CortexKit can't ask "Verify
it's you" yet, `plan` ends with a row whose `component` is `operator_prompt`, with
the action `configure`. It isn't a module: `module_id` is null and nothing is
downloaded. It comes last, after everything else is installed, and it never makes
setup fail:

The same part changes the one Linux setting that keeps programs from looking into
each other, `kernel.yama.ptrace_scope`, when it is 0. Until then, the vault gives its
keys to no command of a Fonso, on any computer, and where Alfonso is installed, its
window stays empty. The texts name Alfonso only where it is. The person
types one password for everything on the page. The row, the question's kind and the
states are the same, whatever is missing; only the texts differ. With more than one
thing, `body` has a numbered heading as an entry of its own before each thing's text.

It also installs the packages that a module's own doctor asks for with a
`setup_step`. On Linux, the only one that installs something is `aft.bubblewrap`: bubblewrap, on Ubuntu, Debian,
Fedora, Red Hat and systems made from them. The commands are `ck`'s own; the module
names only the id, and an unknown id changes nothing. When the module itself is still
to be installed, the row is there if the step may be needed, and ends as `done` when it
turns out not to be. The step `aft.saved_keys` stands for the setting above, which
setup sees by itself.

What a person leaves here isn't lost: [`ck stack status`](#ckstackstatusv1) lists it
in `unfinished` at any later time, and another run of setup asks again.

1. A `question` of kind `operator_prompt` with one choice, "Do it now". Its optional
   member `headings` (since `ck` 0.25.37) lists the places in `body` that are headings,
   counted from zero, for example `[1, 3, 5]`. The lines after a heading belong to it.
   Leaving the question means "Not now" and gives the state `not_now`. The question is missing when there
   is nothing an administrator could install; then the row goes straight to
   `limited`.
2. `prompt`, while the system's own window asks for the administrator's password, then
   `prompt_end`. Closing that window also gives `not_now`. Installing packages can
   take some minutes after that. The state stays `working`, and its `text` says what
   setup does or waits for.
3. `done`, or `limited` with a sentence: the administrator's password was refused,
   the account has no password that CortexKit could ask for, another file on the
   computer turns the setting off again at the next start, the kernel has no such
   setting (said only where Alfonso is installed), or the packages couldn't be installed. After the packages, setup asks the
   module's doctor again, and only its answer counts.

A `limited` line of this part can have two more members (since `ck` 0.25.39), always
both. They are there when the password wasn't accepted and this account may not act as
an administrator on this computer, so that trying again can't help. A closed window is
`not_now` for these accounts, too.

- `reason` is the code `needs_administrator`. A reader that doesn't know `reason` shows
  `text`.
- `command` is one shell command that an administrator copies and runs on this computer,
  under any account. It has about 10 to 40 lines. Show and copy it unchanged, with its
  line breaks: unlike other texts, it isn't shortened. It needs no file of this person,
  works in `sh`, `bash`, `zsh` and `fish`, can run twice, and prints one line when it
  has worked. The next run then finds nothing missing.

The [sample](../vectors/ck-setup-stream-v1/README.md) is
`operator-prompt-alone-needs-administrator.jsonl`.

A run that installs only Alfonso has this part when the setting is 0. A run for one module, `--choose`, `--uninstall` and `--dry-run` don't have this part.
In a terminal, `sudo` asks instead. `ck setup --yes` neither asks nor does it; it
says how to do it later.

**PowerShell 7 on Windows** (since `ck` 0.25.42). Windows' sandbox can't start the
PowerShell that comes with Windows. When Agent Foundational Toolkit finds neither PowerShell 7 nor Git
Bash, its doctor asks for the step `aft.powershell`, and setup installs PowerShell 7 with
winget. Until then, the commands of its Fonsos run without limits, or not at all where a
person has chosen a sandbox for them. The component, the action, the question's kind, `headings` and the states are
those from above. Without winget, setup offers nothing, and the module's finding only
informs. These things differ:

- The row's `name` is "PowerShell 7", and not "Verify it's you".
- There are no `prompt` and `prompt_end` lines: Windows asks nothing, and no
  administrator is needed. After "Do it now", the state is `working` until winget has ended.
- `limited` says that the download failed, that the disk is full, that it took more than
  15 minutes and setup ended it, or that another reason is in the log. It is also
  `limited` when winget succeeded and the module's doctor still has the finding. There is
  never a `reason` or a `command`.
- The samples are `operator-prompt-powershell.jsonl`, `-not-now.jsonl` and `-limited.jsonl`.

The v1 error codes are `bad_args`, `ckni`, `setup_running` (another installer
holds the install lock; retry), `plan_changed` (the installation changed while
the question was open; nothing was applied; retry with a new plan),
`bad_command` (a rejected input line; setup continues),
`choice_refused` (a checklist answer omitted a locked or required part; the
sentence names the parts, `retry` is false, and setup asks again with a new `id`
and the original starting ticks),
`macos_too_old` (this Mac's macOS is older than CortexKit supports, and nothing was
downloaded or changed; the sentence names both versions and what to do; `retry` is
false; removing with `--uninstall` never gives this code),
`not_installed` (finish setup first; `retry` is false),
`daemon_not_running` (start CortexKit and try again; `retry` is true),
`needs_repair` (use Repair with setup; `retry` is false),
`vault_locked` (the vault waits for its password since the computer started, and
nothing was changed; `retry` is true once it is open), and
`vault_restart_failed` (setup could not restart the Credential Vault after
an interrupted recovery-word import). Show unknown codes using
their `sentence` and `retry` fields. Setup keeps the same install lock behavior
as terminal setup, including releasing it while waiting for a checklist answer
or confirmation and checking for changes when it takes the lock again.

`ck setup --stream --bootstrap-desktop` uses the same shell startup file or
Windows user PATH as the terminal installer so new terminals can find `ck`.
If the shell file cannot be used safely, Setup leaves it alone and records why
in a setup log without changing the event stream.

Before the installed `ck` takes over, `ck setup --stream --bootstrap-desktop`
uses these error codes, besides `macos_too_old` from the list above. The technical
cause is in `detail`; the person-facing sentence is exactly the text below, with
the values for what stands in `<…>`. A code can have more than one sentence.

| Code | Retry | When | Sentence |
|---|---|---|---|
| `download_failed` | true | The connection, name resolution, timeout or TLS fails, except as in the next row; HTTP 408, 429 or 5xx; or a transfer ends early. | CortexKit couldn't be downloaded. Check the internet connection and try again. |
| `download_failed` | true | A proxy is set on this computer and doesn't let the connection through. `<address>` has no name or password. `<place>` is `CortexKit's settings`, `this computer's network settings` or the variable's name, such as `HTTPS_PROXY`. `<what>` is, for example, `didn't answer`, `refused the connection (status 403)`, `wants a sign-in` or `didn't accept the name and password`. | CortexKit couldn't be downloaded. The proxy `<address>` from `<place>` `<what>`. Check the proxy or ask your network's administrator, then try again. |
| `download_failed` | true | Neither the built-in certificate list nor this computer's own has the authority that signed the server's certificate, or the system didn't give its list within three seconds. | CortexKit couldn't be downloaded. A program on this computer or in its network inspects encrypted connections, but its certificate can't be found on this computer's list. Ask the administrator to add it there, then try again. |
| `list_unusable` | true | Another HTTP answer, an absent or bad signature, a stale or malformed list, a tag/version mismatch, or a missing or malformed system entry, digest or size. | CortexKit's download list can't be used right now. Try again later. |
| `setup_too_new` | true | The listed core is older than this bootstrap. | This Alfonso Setup is newer than the CortexKit it can download. Try again later. |
| `download_damaged` | true | The downloaded size or SHA-256 differs from the signed list, the ZIP is invalid, or the extracted program differs from its digest. | The download arrived damaged, so it was deleted. Try again. |
| `no_space` | true | The disk is full or the person's quota is exhausted during this step. | There isn't enough free space to set up CortexKit. Free some space and try again. |
| `cannot_write` | true | Another local file error prevents this step from saving its files. | Setup couldn't save its files on this computer. Try again. |
| `unsupported_computer` | false | CortexKit has no supported target for this computer. | CortexKit doesn't run on this kind of computer yet. |
| `other_ck` | true | An existing `ck` is not owned by CortexKit; nothing is changed. `detail` names it. | A program named ck that CortexKit didn't install is in the way. Move it aside, then try again. Setup changed nothing. |
| `other_app` | true | An Alfonso app that CortexKit didn't install stands where setup places its own; nothing is changed. `detail` names it. | An Alfonso app that CortexKit didn't install is in the way. Move it aside, then try again. Setup changed nothing. |
| `setup_running` | true | Another installer command held the install lock for 30 seconds. | Another installer is changing this installation. Wait for it to finish, then try again. |
| `setup_unavailable` | false | The install folder holds an installation that setup can't continue: there is no install record of the person's own, the record or the journal can't be read, or `ck` isn't a regular file of the person. | CortexKit's folder on this computer holds files that Setup doesn't know, so it changed nothing. |
| `setup_unavailable` | false | An uncommon refusal fits none of the classes above. | Setup couldn't start on this computer. Restart the computer, then open Alfonso Setup again. |

Failures after the installed `ck` takes over use that program's own events. Its
`start` and `summary` name the log with the exact cause in `log_path`. In `start`
that is null only when setup refused before it opened a log.

#### Only what an administrator has to allow

`ck setup operator-prompt --stream` (since `ck` 0.25.39) runs the part `operator_prompt`
from above alone, on an installation that is already there. An app offers it where a
person meets the gap: when [`server.describe`](control-plane.md#can-the-person-confirm-here)
says `setup_required`, or when `unfinished` of [`ck stack status`](#ckstackstatusv1) has an
entry with the component `operator_prompt` and `in_setup: true`. An app looks for
`operator-prompt-setup/v1` in `server.describe.capabilities`; without it, this `ck`
doesn't have the command.

```text
start (mode operator_prompt), plan, question, part, prompt, prompt_end, part, summary, end
```

On Windows, `prompt` and `prompt_end` are missing.

- `plan` has only the row `operator_prompt`. It covers everything that is missing, as at the
  end of a setup: the question whether it's you, the Linux setting and the packages.
- When nothing is missing, the row's action is `keep`. No question follows, and the part
  is `done` with a sentence. macOS always answers like this, and Windows unless
  PowerShell 7 is missing.
- `question`, `part` and `prompt` are those of the part in a setup, with the same texts.
- The part's state says what came of it. `exit_code` is 0 for every one of them, also for
  `limited`. Another exit code comes with an `error` line, or with 130 after `stop`.
- Settings protection may have waited for somebody who can be asked. If so, it's turned on
  after the part, and `summary` has `settings_protection` as after a setup.
- It takes no install lock, because it changes no part of CortexKit. On a computer where
  setup hasn't finished, it's refused with `not_installed`.

When `end` arrives, the service already knows: the next `server.describe` gives the new
state, so the app can repeat what the person wanted to do. Nothing has to be restarted.
The service keeps an answer for two seconds, so `ck` waits before `end` until it has
looked again, at most four seconds. If the service doesn't answer or needs longer, the
run ends all the same with the state `done`: the question whether it's you is asked
without that answer.

#### An update before setup

If the installed Credential Vault or service is too old for what setup is about to
do, the same run first updates CortexKit and then goes on. The stream has no new
lines for that:

- `plan` comes once and covers both. A row that the update changes has the action
  `update`, with `from_version` and `version`, also when setup itself wouldn't
  touch that part. The programs for local MCP servers belong to the row `plexus`.
- The first sentence in the `body` of `confirm_plan` names the versions, for example
  "This computer has CortexKit 0.24.99. Setup updates it to 0.25.33 first, then goes
  on." One yes is for the whole run. The update takes a backup without asking.
- While the update runs, its rows are `working`. Sentences about the update as a
  whole, such as "CortexKit restarts now. Your chats wait until it's back.", are the
  `text` of the row `core`, or of the first updated row if `core` isn't one. After
  that one, nothing may come for minutes. `prompt` and `prompt_end` announce "Verify
  it's you".
- An updated row stays `working` until setup is through with that part too. Then it
  gets its one final state.
- If the update doesn't succeed, an `error` line has one of the codes for
  [updates](#updates), a `notice` says that setup itself hasn't changed anything, and
  `end` has the exit code of the update. If the person declines "Verify it's you", a
  `notice` says so, `nothing_changed` follows, and the exit code is 0.
- `plan_changed` also comes when the update leaves an installation for which setup
  would have to install something else than the confirmed plan says.
- In a `--choose` run the checklist comes first and isn't asked again after the
  update.
- A dry run says "Setup would update it to 0.25.33 first, then go on." in a `notice`,
  and the plan has the same rows.

The update is a process of its own, as with `ck upgrade --stream`. A `stop` ends
setup; the update goes on by itself. Setup runs at most one update. A part that is
still left out afterwards because of an older service is named in a `summary_note`.

#### Continuing on an existing installation

`ck setup --stream --bootstrap-desktop` can be repeated. It continues an
installation that stopped halfway, and it adds the regular Alfonso to one that
came from the terminal. The installation must have an install record
(`installer-manifest.json`) of the person's own that names the installed `ck`,
and that `ck` must be a regular file of the person, or missing.

- An installed `ck` that matches its record and is as new as the small app's, or
  newer, takes over as it is.
- An older, missing or changed one is first replaced with the one from the signed
  release list. A changed one is copied beside setup's logs before that, as
  `replaced-ck` (`replaced-ck.exe` on Windows), readable only by its owner. The
  newest copy replaces the one before it, and the log names its path.

The new `ck` stays when the person then cancels at the plan. Services and modules
that are already installed keep their versions, as after the terminal installer,
unless one of them is too old for this setup; then an
[update comes first](#an-update-before-setup).

The small app's `ck` starts the installed one as `ck setup --stream
--continue-desktop-setup`, on the same pipes, with `--parent-window` on Windows,
and passes on its exit code. The app sees one stream. `--continue-desktop-setup`
stands in for the archive check of an uninterrupted first install, where the
installed `ck` has just been downloaded. It is ordinary setup, including its
recovery of an interrupted transaction, with these differences: the regular
Alfonso is one of its parts, its download is kept for Continue, and an app
from another release is replaced with the listed one. It needs `--stream` and
accepts no other option except `--parent-window` on Windows.

An intact Alfonso from another release isn't touched while it, or one of its
helper programs, may be running. Setup keeps the listed version as a
[version that waits](#ckappplacev1), ends with exit code 0 and without
`installed_app`, and a `summary_note` tells the person. There is nothing to
continue with then: the person already uses Alfonso. A damaged Alfonso is repaired
even while it runs. If a version was already waiting, setup installs it first
when Alfonso is closed. When the listed version is in place, no other one waits.

Send one JSON object per stdin line, at most 64 KiB. Malformed, oversized,
unknown and out-of-state lines produce `bad_command` without changing the open
question or setup state. On Unix, a run that could not isolate its process
group also rejects `stop` with `bad_command` rather than signalling its launcher.

| Command | Meaning |
|---|---|
| `{"type":"answer","id":1,"choice":0}` | Answer the open single-choice question with choice index 0. |
| `{"type":"answer","id":1,"choice":null}` | Leave the question as Escape would. |
| `{"type":"answer","id":1,"choices":[0,1]}` | Answer the open checklist with the complete ticked set, not just the changed rows. |
| `{"type":"answer","id":1,"choices":null}` | Leave the checklist as Escape would. |
| `{"type":"secret","id":2,"words":"…"}` | Supply recovery words for the open request. The import receives them on stdin, not on the command line. A wrong entry opens a new request with a new ID. |
| `{"type":"secret","id":2,"words":null}` | Skip the import; setup says how to do it later. |
| `{"type":"stop"}` | Interrupt setup as Ctrl+C would. During recovery-word import, setup interrupts the import and waits for the vault restart before ending. |

An answer must contain exactly one of `choice` and `choices`. On the checklist,
`choice` is accepted only with null; on a single-choice question, `choices` is
never accepted. Indexes must be integers in range, without repetitions.
Violating any of these rules produces `bad_command` and keeps the question open.

Only one question or secret can be open at a time. Closing stdin leaves the
open question or secret and any later ones. If the reader closes stdout and a
write fails, `ck` stops writing and takes the same leave paths. After changes
start, closing a pipe does not interrupt work: setup finishes its current step
and any later step that needs no answer.

Secrets are never written to stdout or the log. Detailed diagnostics and
non-secret child output go to the log. The app can offer actions such as opening
the log or trying again. When setup cannot continue, the final notice says
“Setup could not continue. See the log, then try again.” If a proxy stopped the
download, the notice, and the `text` of a part that failed for it, name the proxy
and where it is set instead. A first computer creates
its recovery key in the app, not through the stream. Choosing to add a computer
to the others leaves sign-in and pairing to the app.

Exit codes: 0 finished or nothing changed; 1 a part failed, setup stopped
part-way, or `--choose` requires an installed, running setup in working order;
2 refused before applying changes; 130 interrupted. Recorded samples
are in [`vectors/ck-setup-stream-v1/`](../vectors/ck-setup-stream-v1/).

#### Updates

```text
ck upgrade --stream --plan <digest> (--backup | --no-backup) [--parent-window <handle>]
ck upgrade --follow <run id>
ck upgrade --stop <run id> [--json]
```

`--stream` starts an update and prints its lines. It asks no questions and reads
nothing from stdin, so the plan and the answer about the backup are both
required. `--plan` takes the `digest` that the person approved in
[the review](#ckupgradev1). `--parent-window` is checked and has no effect: the
service shows "Verify it's you", and it isn't told about a window.

The update is a process of its own that belongs to nobody. It writes each line to
`updates/<run id>.jsonl` in the installation folder, readable only by its owner,
and flushes it. The first line is on the disk before anything changes. A file
that is empty or can't be read, as after a power loss, is that of a run that was
cut off, and its name says when it began. `--stream` only prints that file. The update goes on when the app
closes, when `--stream` is ended, when the service restarts, and when it replaces
`ck` itself. There is one update at a time on a computer, also when it runs in a
terminal or in the full-screen `ck`; every one of them writes such a file. The
five newest files are kept. Later runs have greater ids, also after the clock was
set back.

`--follow` prints the file of a run from its first line and ends with it. Both
commands exit with the `exit_code` of the last line.

The lines are those of setup, with these differences. Unknown types, fields,
codes and phases can come later; ignore what you don't know.

The plan lists parts in the order the update starts them. The service goes
first. Model Runner and Third-Party Harnesses go after the other modules, in
that order, so their restart waits don't hold up those modules. The menu,
`ck` itself and the app download still go at the end.

A run that replaces `ck` can end with a `notice` asking you to update an
installed part again with the new command. The notice does not change the result
of the run that just completed.

Each line recorded by a run has a boolean `can_stop`. It's true until just
before the first change. A recovery run or a run started from the full-screen
`ck` starts with it false. An older run
doesn't have the member; treat it as false.

| Type | For an update |
|---|---|
| `start` | `mode` is `upgrade`. New: `run_id`, `plan_digest` and `at_ms`. `version` is null when the plan comes later. |
| `plan` | Each row also has `finish` (`service_restart`, `module_restart` or `app_restart`). `component` is an `id` of the [check report](#ckupgradecheckv1). There is no `plan` line when nothing could be planned. It comes after `prompt` when the run first had to finish an update that was cut off, and in a run from a terminal. In the second case `plan_digest` in `start` is null if a prompt came first. |
| `prompt`, `prompt_end` | "Verify it's you", before anything is downloaded. Optional and repeatable: none when the service doesn't ask before it stops a module (`confirm_module_control`), one normally, and a second one after the service has restarted, because the approval ends with the old service. The second `sentence` says why. |
| `phase` | New. `phase` is `download`, `backup`, `install`, `restart`, `check` or `sharing`, with a `text` for the person. Phases can repeat. `backup` can include `done_bytes` and `total_bytes`, `component` when known, and `elapsed_ms` on the last line of the phase. `restart` is written before the service goes down, and nothing comes between the two. After it, nothing may come for minutes. |
| `can_stop` | The run is about to make its first change. This line has `can_stop: false`; it is written before the change itself. |
| `waiting` | A module still accepts work and is finishing steps before restart. `part` identifies the part in the plan; `module_id` identifies the supervised module. `waiting` lists anonymous `{kind, phase?, since_ms}` steps oldest first, `more` counts entries not shown, and `ends_in_ms` is the maximum time left. An empty list means no work can be named. Emitted when the work changes and at least every ten seconds while the wait is observed. |
| `waiting_over` | The accepting wait for `module_id` ended. Later events show what happens to the part. |
| `notice` | A sentence to keep visible. One comes when the run first completes an update that stopped between two parts, one after the plan when it first finished or undid the part at which an update was cut off, and one when an earlier run has found that the app's new version can't run on this computer. That version isn't in the plan then. After an update that failed or ended `partly`, one names the parts that ran before and are off now, and what helps: a restart of CortexKit, or its check. Its `causes` have a `part_not_running` for each of them, and the `error` that follows has them too, after its own. |
| `plan`, `end` | Can have `needs_approval` with the rows of [`ck.upgrade/v1`](#ckupgradev1): in `plan` what will be left out, as far as the release list tells, and in `upgrade` of `end` what was. `end.upgrade.not_running` names modules that didn't run before the update and don't after it; that doesn't make the run fail. `end.upgrade.worse` lists the ids of parts that ran well before the update but don't at its end. |
| `part` | `done`, `failed` and `skipped` are final. The `text` of a failed part says which version runs now. The app is `skipped` with `reason: "app_needs_newer_system"` when its new version can't run on this computer. The installed version stays, and the run is no failure. The same is true for `reason: "needs_approval"`: the service wouldn't have started the new version, and `text` says why. If only some programs of a part stay out, the part is `done` and a `notice` names the module. A part whose module doesn't run after the update, as before it, is `done`, too: its new version is installed, `text` says that it isn't running, and a `notice` near the end names it once more. A part that is updated and can't be used yet, because another part that it needs doesn't run, is `done` as well, and a `notice` near the end names both. |
| `nothing_changed` | New: `reason`, which is `up_to_date`, `not_approved`, `needs_approval` when the service wouldn't have started any of the new files, or `app_needs_newer_system` when the only thing to update was a version of the app that can't run on this computer. A "no" from the person is no error, so there is no `error` line. |
| `error` | Can have `detail`, as described above. A run from a terminal ends with the code `recovered` when what it put back after a cut-off update was `ck` itself. The `ck` that is there now goes on at once, as a new run. |
| `end` | New: `at_ms` and `upgrade: {result, app, undo}`. `result` is `updated`, `partly`, `nothing_changed`, `stopped` or `failed`. When stopped, `app` and `undo` are null and the line carries `sentence: "The update was stopped. Nothing was changed."` Otherwise `app` is the new version of the app, `{version, state}` with `waiting` or `placed`, or null. `undo` is `{update_id, available_until_ms}`, or null when there is no backup or when an undo would already be refused, for example because a new version has saved data that the old one can't read. Since `ck` 0.25.85, a run that another computer started and that ended with an error before it changed anything has `result: "nothing_changed"`; older versions say `failed`. An undo is possible until the new version has run well for a day, so `available_until_ms`, a day after the update, is the earliest end. `upgrade` is null when there was no run or when it was cut off. It can have `settings_protection: {"state": "on"}`, only when this run turned settings protection on. |

The `plan` and `end.upgrade` objects can also carry `still_to_do`, with the
[rows described below](#ckupgradev1). The plan says what still needs attention
before the attempt; the end says what is still left. Updating only the Chrome
extension counts as `updated` even though no program changed.

`at_ms` is wall-clock time, which can jump. Don't compute with it.

Every `text` and `sentence` is one line of at most 300 characters, without
control characters, paths or ids.

`--stop` (also in `ckni`) takes the id of the specific run, not the newest run.
It can withdraw an open question, cancel downloads or stop a backup in progress,
but it cannot stop a run that has already started making changes. Completed
downloads are kept in the cache. After the first change the person can still
say no to a later prompt; installed parts then keep their new versions.

With `--json`, `--stop` prints one object. Exit status 0 with
`{"stopped":true,"run_id":"…"}` means that the run ended without changes. If
the stop is accepted but the run isn't finished within 15 seconds, the command
exits 2 and reports `{"stopped":false,"accepted":true,"run_id":"…","sentence":"…"}`.
Repeat the same command with the same id to check again. A refusal also exits 2,
with `stopped: false`, `run_id`, `code`, `causes` and `sentence`. The codes are
`too_late` (the run goes on), `already_ended`, and `run_not_found` (as for `--follow`).

A part that doesn't work after its update goes back to its old version if that
can still run: its databases are unchanged, or this run's backup has them and
they go back too. Otherwise the new version stays, and the part's `text` says
that it doesn't run, and to run the check of CortexKit to see why. The part counts
as updated: the next run goes on with the others, and a repaired release replaces
it.

CortexKit is `done` only when the service and `ck` are both at the planned
version. If the new service runs but `ck` still needs its update, the core part
is `failed` and the run is `partly`, with cause `core_update_incomplete`. The
cause names the old command, not CortexKit as an updated part.

When the databases of a part that keeps permissions went back, the `sentence` of
the error also says that permissions removed since then may count again and new ones may be gone. For Approvals
it adds that answered questions may be asked again.

| `error` code | Meaning |
|---|---|
| `plan_stale` | The plan isn't the current one any more, and nothing was changed. Show the new review. With `recovered` (`finished` or `put_back`), the run first dealt with an update that was cut off, and that worked: the part at which it stopped is finished or has its old version again. |
| `upgrade_running` | Another run goes on. This is the first line, with `seq` 0 and the `run_id`, `phase` and `component` of that run, which may be null. The lines of that run follow from its first one. |
| `backup_not_possible` | Nothing was changed. The `sentence` is the `reason` from the review where that is known. |
| `vault_locked` | The vault waits for its password since the computer started. Nothing was changed. The run can start again once the person has opened the vault. |
| `busy` | Another `ck` works on the installation. |
| `macos_too_old` | This Mac's macOS is older than CortexKit supports. There is no run, `run_id` is null, and nothing was downloaded or changed. The `sentence` names both versions and what to do. |
| `service_not_installed_by_setup` | The plan would replace the service, but Setup did not install it. The run refuses before downloading any archives, with `retry: false`. |
| `service_definition_edited` | The plan would touch the CortexKit service definition, but somebody edited it. The run names the file and refuses before downloading any archives, with `retry: false`. |
| `download_failed` | Nothing was changed. If a proxy is the cause, the `sentence` names it. |
| `update_failed` | This run changed nothing, or the run couldn't finish an update that was cut off. |
| `partly_updated` | Some parts are updated, and others aren't. Starting the update again finishes it. |
| `cannot_verify` | The service couldn't ask "Verify it's you", so nobody answered. |
| `interrupted` | The process of the run ended without a last line. The command that prints adds this line and an `end`; the file doesn't have them. |
| `bad_args`, `ckni`, `not_installed`, `run_not_found`, `not_started` | There is no run, and `run_id` is null. `ckni` means that `ckni`, the `ck` for scripts that never asks anything, was called. `not_started` can be tried again. |

The other `index.reason.code` values of the [check report](#ckupgradecheckv1) come
when no update can be planned.

Exit codes for the run: 0 updated, up to date or not approved; 1 partly updated, stopped, failed or
interrupted; 2 refused before any change. Recorded samples are in
[`vectors/ck-upgrade-run-v1/`](../vectors/ck-upgrade-run-v1/README.md).

### Open a Catalog link in Alfonso

```text
ck --json app open alfonso-desktop alfonso://catalog/@scope/name
```

The one optional address, at most 200 bytes, asks Alfonso to show a Catalog
package, not act on it. With a supporting service, the JSON reply follows the
[`app.open` contract](control-plane.md#appopen-and-connectiondescribe) with an additional `show`
member: `given` if the service handed the page to Alfonso's connection or
`waits` if the service is holding it for a watch.
An invalid address or a second argument exits 65 without printing JSON or the
address itself. Omitting the address preserves the ordinary app open.

On Linux, the desktop entry passes `%u` to this command when the installed app
has no `alfonso-launcher` beside it. With that launcher, and on Windows, the OS
passes the address as the launcher's only argument. That launcher validates it
before sending `app.open` with `show` to the service; it never passes the address
as an argument to Alfonso itself.

### `ck.app.open_after_setup/v1`

On refusal, `causes` stands beside `reason` and `sentence`.

```text
ck app open alfonso-desktop --after-setup <index_pair_sha256> --json [--bootstrap-desktop]
```

Checks the Alfonso that a first install placed and opens it. The argument is the
`index_pair_sha256` from the last line of that install's
[setup stream](#cksetupeventv1): 64 lowercase hexadecimal digits. The small
downloaded Alfonso runs its own `ck` with `--bootstrap-desktop`. That `ck` hands
over to the installed one if the kept signed release list or setup's install
record names exactly that file.

On success the object has `opened: true` and the exit code is 0. That includes an
Alfonso that was already open. Otherwise it has `opened: false`, a `reason` and a
plain `sentence`, and the exit code is 1. A refusal changes nothing, so the same
command can be repeated. Show an unknown reason by its sentence.

| `reason` | Meaning |
|---|---|
| `busy` | Another command is changing the installation. |
| `timed_out` | The checks took longer than 40 seconds. |
| `not_this_install` | The release list, the kept record or the installed `ck` isn't from the install that the argument names. |
| `already_opened` | Alfonso was opened before and isn't running, and the kept download is gone. The person opens it by hand. |
| `download_missing` | Setup has no kept download to compare the app with. |
| `download_changed` | The kept download isn't the one in the signed release list. |
| `files_differ` | The installed app isn't what the download contains. `files` lists up to five paths in the app's folder. |
| `signature_rejected` | macOS: the app's signature, team, identifier or version wasn't accepted. |
| `other_copy_running` | macOS: a copy of Alfonso from another folder is open. |
| `open_failed` | The checks passed but the app didn't open. |

The command ends within 90 seconds. Samples are in `vectors/ck-app-open-after-setup-v1`.

### `ck.app.place/v1`

An outcome with a reason carries `causes` beside it.

```text
ck app place-waiting [--wait] [--reopen] --json
```

Puts a new version of Alfonso in place that `ck upgrade` downloaded and kept. The
answer is one line. The exit code is 1 for `failed` and 0 for every other
`state`.

```json
{"schema":"ck.app.place/v1","state":"placed","version":"0.2.0","reopened":true,"reason":null,"sentence":"Alfonso 0.2.0 is installed."}
```

| `state` | `reason` | Meaning |
|---|---|---|
| `nothing` | null | No version waits. `version` is null. |
| `started` | null | Only with `--wait`: a process of its own now waits until Alfonso is closed. Alfonso may quit. |
| `placed` | null | The new version is installed. |
| `waiting` | `app_running` | Alfonso or one of its helper programs runs, so the version still waits. |
| `waiting` | `app_state_unknown` | Nobody can tell whether Alfonso is open, because its lock can't be read. The cause is on stderr. |
| `waiting` | `busy` | Another `ck` works on the installation. |
| `waiting` | `placing` | Another `ck` is putting the version in place right now. |
| `failed` | `download_changed` | The kept download isn't the one in its signed release list. It was deleted. |
| `failed` | `withdrawn` | The current release list no longer admits the version. It was deleted. |
| `failed` | `not_managed` | The Alfonso that is there isn't the one that setup installed. |
| `failed` | `place_failed` | The version couldn't be put in place. The installed Alfonso didn't change. |
| `failed` | `app_needs_newer_system` | Linux: the version can't run on this computer, because it needs a newer glibc. The installed Alfonso didn't change, and the kept version was deleted. The next update looks again. |

`reopened` says whether this command opened Alfonso. With `--reopen` it does that
after every outcome, unless Alfonso runs. With `--wait` that process waits up to
two minutes and opens Alfonso itself, so the answer `started` has
`reopened: false`; read the result from `app_placement` in the
[check report](#ckupgradecheckv1). Show an unknown state or reason by its
`sentence`. Samples are in [`vectors/ck-app-place-v1/`](../vectors/ck-app-place-v1/).

### `ck.doctor.from/v1`

`--from <file>` accepts one object:
`{schema:"ck.doctor.from/v1",module,operation,code,class,message,at_ms,session}`.
`module` is a valid module id, `code` is a string, and `at_ms` is a nonnegative
integer. Those fields and `schema` are required. The other fields are strings
or null and may be omitted. The file must be regular (no symlink or Windows
reparse point) and at most 16 KiB. Unknown or duplicate keys and trailing data
are refused with `error {code:"from_refused"}` and exit 2. An unknown but
syntactically valid module id is accepted. Only `module` determines check order
and whether a finding explains the failure. Other fields are never inserted
into a sentence, command, report, or issue; the talk can include them only as
fenced, untrusted context in its consent text.

### `ck.doctor.issue_preview/v1`

`ck doctor --issue --json --preview` writes one JSON object:
`{schema:"ck.doctor.issue_preview/v1",digest,targets:[{owner,repository,public,title,text}],kept_local:[{owner,sentence}],gh?:{state,login?}}`.
`digest` is `sha256:` of the canonical compact JSON of `targets`; each target's
keys are sorted. Each `text` is the sanitized body that would be filed in that
target's repository. The preview saves an owner-only snapshot keyed by the
digest; submission does not rebuild the report from a later clock or log tail.
Nothing is filed by previewing.

The report in each target's `text` includes only the module and code of each cause.

To add the person's own words, run `ck doctor --issue --json --preview
--words-stdin`. Write the words as UTF-8 to the child's stdin and close the
pipe. Do not send the words in arguments or environment variables. Input longer
than 4,000 Unicode code points is refused, not truncated: `ck` exits 2 with
`words_too_long` on stderr and nothing on stdout. Invalid UTF-8 or unreadable
stdin is also refused (`words_input`). The same secret scrubber used for report
text runs on the words. Review the result before sending: the scrubber cannot
catch every secret. If nothing remains, the report adds no section.
Otherwise each target's `text` includes an “In the person's own words:” section
in its description. The words are part of the target text and thus of the
digest. When the words change, show a fresh preview and submit only its digest.
Submit takes no words and cannot file one set using the digest for another.

The preview may include `gh:{state,login?}`. `state` is `missing` when the
GitHub CLI is not found, `signed_out` when it reports no working GitHub.com
sign-in, `signed_in` when it reports a working sign-in, or `unknown` when the
check cannot be read or times out. `login`, when present, is the account name
reported by `gh`. Versions of `gh` that do not support JSON status give
`unknown`. Older previews omit `gh`; treat that as `unknown` too. A `gh`
problem does not stop previewing. This information is not part of the snapshot
or its digest.

The [sample streams](../vectors/ck-doctor-stream-v1/README.md) are intended for
reader development. Pin the `ck-doctor-stream-v1` tag (or a later `v1.N` tag)
for stable sample bytes.

### `ck.machine.status/v1`

`machine` and `machine undecide` print the reply of
[`machine.status`](control-plane.md#a-copied-computer) with these extra members:

```text
{op:"machine.status", state:string, machine_id:string, system?:string,
 counts_since_ms?:number, counts_again_ms?:number,
 pending?:{decision:string, at_ms:number, step:string},
 replaced?:{at_ms:number, same_key:boolean},
 choices:[string], can:[string], next?:[string]}
```

`ckni --json` adds `schema:"ck.machine.status/v1"`; `ck --json` does not add a schema
field. `choices` is what the person can decide in this state: `replaces_old` and
`keep_both` for `copied`, `use_again` and `keep_both` for `replaced`, otherwise
nothing. `can` is what this version of `ck` can carry out on this computer. Offer what
is in both, and don't compare versions. `keep_both` isn't in `can` yet, and from
core 0.25.63 on, neither is `use_again`. Where `replaced` is present, `can` is empty.
Core 0.25.55 to 0.25.61 list `use_again`, but it deletes Fonsos and chats: don't offer it.
In `needs_sign_in` there is no new choice, and `next` lists `sign_in` and
`undecide`. In other states, `next` is absent.

A status that can't be read is an error on stderr, never a state. The state `unknown`
is only what the service itself says. `machine undecide` takes back a choice whose
`pending.step` is `vault` or whose state is `needs_sign_in`, and prints the status
after that. It changes nothing when there is no such choice.

### `ck.machine.event/v1`

```text
ck machine replaces-old --json --stream [--from copied]
ck machine use-again --json --stream [--from replaced --replaced-at <ms>]
```

The choice "This computer counts" for an app. `ck` keeps the order that matters: it
finishes the choice only after the vault has said, in this very run, that the saved
keys open here. An app must not call `machine.finish` itself. Both commands go through
the same steps, and the service asks the question that fits the state. No other
argument is allowed. Run the installed `ck` from
[the fixed paths listed for the doctor stream](#ckdoctoreventv1).

`--from` names the state that the person saw, and `--replaced-at` the `replaced.at_ms`
that belonged to it. If the service says something else by now, nothing is changed and
nobody is asked: the `error` has the code `machine_state_changed` and the current status
in `detail.status`.

Stdout is UTF-8 JSON Lines: one flushed object per event, with
`schema:"ck.machine.event/v1"`, `seq` (from 1) and `type`. Ignore types, members and
codes that you don't know. The first event is `start` and the last is `ended`. If
`ended` is missing, read the status again. Exit 2 with empty stdout indicates an older
`ck` without the stream. The texts are written for a person.

| Type | Fields and meaning |
| --- | --- |
| `start` | `version` (of `ck`), `choice` (`replaces_old` or `use_again`; null for arguments that `ck` doesn't know), `status` (the service's reply as `ck` read it, with `next` when applicable, or null when it couldn't be read), `choices` and `can` as in [the status](#ckmachinestatusv1). |
| `phase` | `phase` and `text`, when a step begins: `verifying` (the service asks "Verify it's you" on this computer; left out when the choice was made before), `checking_vault` (on a Mac, the system may ask for the login keychain, and the check waits up to ten minutes for that), `opening_vault`, `finishing`, `starting_modules`. A phase can repeat. |
| `question` | `id`, `kind:"open_vault"`, `reason` (the vault's word, such as `key_missing`, `password_needed` or `key_store_unavailable`), `ways` (which keys help, in the order to offer them: `recovery_key`, `password`), `again` and `text`. `again` is null for the first question, otherwise `wrong_recovery_key`, `wrong_password`, or `still_closed` when the key was taken and the saved keys don't open all the same. |
| `progress` | `waiting_for`: the ids of the modules that aren't up yet, whenever that changes. |
| `error` | `code`, `sentence`, `causes`, and where it applies `next` (a command that helps) and `detail`. A line that doesn't answer the open question gives the code `bad_command`, without `causes`, and the question stays open. |
| `ended` | `outcome`, `exit_code`, and the members in the next table. |

Answer a question with one JSON line on stdin, at most 64 KiB:

```json
{"type":"answer","id":1,"way":"recovery_key","secret":"<the 24 words, separated by spaces>"}
{"type":"answer","id":1,"way":"password","secret":"<the vault's password>"}
{"type":"answer","id":1,"way":null}
```

`way:null` means that the person has none of the keys or doesn't want to go on: the
choice is taken back. With the reason `key_store_unavailable` the choice stays, because the
person can also unlock the system's password store and go on. The secret goes to the vault's program on a pipe. It's never in
an argument, a log or an event. When stdin ends while a question is open, the choice
stays as it is. A closed stdin or stdout ends nothing else: once the keys have opened,
`ck` goes on to the end.

| `outcome` | `exit_code` | Meaning |
| --- | --- | --- |
| `counts` | 0, or 1 when a module isn't healthy | This computer counts. `text` and `modules` (a [`ck.stack.result/v1`](#ckstackresultv1) of the wait for the modules, at most 120 seconds). Older versions could also report `sign_in` with the command to sign in again. |
| `sign_in` | 0 | This computer is ready for sign-in, but the other computer still counts. `text`, `modules` (the wait result for the parts that may run), and `sign_in: "ck account login --pair"`. Running `use-again` again in this state doesn't ask for verification again. |
| `taken_back` | 1 | Nobody could open the saved keys. The choice was taken back, and nothing else was changed. `text` and `causes`. |
| `waits` | 1 | The choice stays, and nothing runs until it's finished. The same command goes on from there, and `ck machine undecide` takes it back. An `error` stands before it, unless stdin ended. |
| `refused` | 2 | Nothing was changed. An `error` stands before it. |

After a lost answer of the service, `ck` reads the status and never sends a change
twice. The code of an `error` is the service's own for its refusals, for example
`operator_declined`, or one of these causes of `ck`: `machine_bad_args`,
`machine_needs_person` (also for `ckni`), `machine_not_waiting`,
`machine_service_unreadable`, `machine_state_changed`, `machine_vault_not_opened`,
`machine_vault_too_old`, `machine_vault_unsure`, `vault_key_store_unavailable`.
`vault_key_store_unavailable` means that the system's password store is locked or doesn't
answer, for example on a Linux computer that signs in by itself.
`machine_vault_not_opened` means that the vault didn't take the key from here, for
example because it needs a new password from a terminal. Send the person to
a terminal then, and don't ask for the key again.

Recorded samples are in [`vectors/ck-machine-v1/`](../vectors/ck-machine-v1/README.md).

### `ck.machine.show/v1`

`machine show`: `{schema, file:{path:string,machine_id:string|null,error?:string},
daemon:{running:false}|{running:true,pid:number,machine_id:string|null},
differ:boolean, status?:object, status_error?:object}`. `differ` is true only when both
ids are known and unequal; otherwise false. This command works without a daemon.
`status` is the reply of [`machine.status`](control-plane.md#a-copied-computer). When a
running service didn't give one, `status_error` has `code`, `sentence` and `causes`.
Both are absent without a service, and with one that is older than the question.

### `ck.machine.adopt/v1`

`machine adopt <id> [--force]`: `{schema, path:string, machine_id:string,
previous:string|null, takes_effect:"next_daemon_start", daemon_running:boolean,
daemon_serves:string|null, note:string}`. `previous` is null if the old file could not be
read. Without `--force`, a reachable daemon refuses adoption. With `--force`,
the stored id changes, not the identity of the already-running daemon. Adoption also
renews what the service remembers of this computer, because that belongs to the id.
So it is refused, also with `--force`, while the running service says that this
computer was copied or replaced, and while it doesn't answer that question. `note` is a
sentence for the person that names `ck machine` for a copied computer.

### `ck.backup/v1`

`ck backup --json` and `ckni --json backup` print the same object, both with `schema`:

```text
{schema:"ck.backup/v1", state:string, setup:string|null, text:[string], next:string|null,
 last_backup_at_ms:number|null, next_backup_at_ms:number|null,
 used_bytes:number|null, limit_bytes:number|null, overview:{}}
```

| `state` | Meaning |
| --- | --- |
| `on` | This computer is backed up. `overview.state` can still name a problem, such as `failing` or `out_of_credit`. |
| `paused` | Somebody paused backup. |
| `waiting_for_person` | Backup isn't on yet: somebody has to say yes. |
| `setting_up` | Backup is being turned on. |
| `off` | Backup isn't on. `setup` says why. |
| `unknown` | Backup and Restore reports a state that this version of `ck` doesn't know. |

`setup` is the state's own name in Backup and Restore, for example `needs_account`,
`needs_recovery_key`, `needs_credit`, `needs_approval`, `removed`, `keys_lost`, `copied` or
`failed`. It is `null` if Backup and Restore doesn't send one, and new names can appear.
`text` holds the lines that `ck backup` prints, and `next` the one command that comes next,
or `null` if there is none or no command can do it. Both are for showing; their wording can
change. `last_backup_at_ms` is `null` before the first backup. Sizes are in bytes, and a
limit of 50 GB is 50,000,000,000. `overview` is the whole answer of `backup.overview`,
unchanged.

If the state can't be read, stdout stays empty, the error is on stderr, and the exit code
isn't 0. `backup on`, `off` and `now` have no JSON form and refuse `--json`.

### `ck.quota/v1`

`quota [<provider>]`: `{schema,result:[JSON]}`, the quota provider's existing
response with `schema` added. A top-level array is not accepted.
The array's contents belong to the quota provider rather than a fixed ck
record shape: provider/account records retain usage windows, spend pools,
identity/status and freshness/collection diagnostics exactly as reported.
`--verbose` and `--redact` are text-rendering flags, not JSON
transformations; the JSON retains all accounts and identity fields. The
provider argument validates a provider id but does not filter this raw payload.

### `ck.safety.status/v1`

`safety`: the daemon's `config.safety_levels` reply with `schema` added.
It lists the settings in each level and reports whether settings approvals
are protected by a key (`stamped`). `matches` names an exact level when there
is one; otherwise `nearest` and `differs` describe the closest level and the
settings that would need to change.

### `ck.safety.set/v1`

`safety set <open|balanced|careful|locked>`:
`{schema, safety_level:string|null, safety_level_changed:boolean|null}`.
`safety_level` is null if the requested level was not fully applied.
`safety_level_changed` is null if the command could not determine whether
settings changed. If the level isn't in force the object also includes
`safety_level_reason`: `"declined"`, `"timeout"` (nobody answered),
`"unavailable"`, `"failed"`, or `"waiting"` if the change waits for the person's
approval. Only `"waiting"` ends with exit code 0. Read an unfamiliar reason as
"not set yet", not as a decline.

`safety_level_left_out` is present if the level is in force except for modules
whose settings file CortexKit doesn't accept: `[{module_id:string, file:string|null,
setting:string|null}]`, with the file's full path and a JSON pointer to the
setting at fault. The exit code is 0 then. If nothing could be changed because of
such a file, the level is `"failed"`.

### `ck.stack.status/v1`

`stack status [--timeout <secs>] [--quick]`: `{schema, source:"daemon"|"manager+roster",
manager:"loaded"|"running"|"not_loaded"|"unknown",
stopped_marker:"absent"|"present"|"stale"|"unknown", stopped_by_person:boolean|null,
login_start:"on"|"off"|"unknown", daemon_pid:number|null,
daemon_start_time:number|null, daemon_version:string, roster_error:RosterError|null,
manager_error:string|null, modules:[{name:string,
state:"running"|"stopped"|"indeterminate", health:"healthy"|"unhealthy"|"unknown",
detail:string|null}], menu?:{modules:[MenuModule]}, unfinished:[Unfinished]|null}`. The timeout bounds the daemon wait
and the look for `unfinished`, which go on side by side (default 2 seconds).
`stopped_by_person` reflects the stop marker: `true` when present, `false` when
absent or stale, and `null` when it could not be read. `login_start` reports the
stack service's persistent login-start setting, independently of whether it is running.
When offline, the report uses the service manager and the roster; daemon version
and module health are `"unknown"`. Exit 0 means a report was rendered, not that
the daemon, manager or roster was readable; exit 2 means no report could be
rendered.

`causes` is on the report for `manager_error`, inside `roster_error`, and on each `unfinished` row.
While this computer waits for the answer which of two computers counts, the report's
`causes` begin with the service's `copied_computer` or `replaced_computer`.

`menu` is there only with `--quick`, and only when `source` is `"daemon"`. It is what the
CortexKit menu shows of the modules, from the same reply of the service as `modules`.
Each entry is `{module_id:string, display_name?:string, state:string, enabled:boolean,
configured_enabled?:boolean, health:string}`, with the values that
[`module list`](#ckmodulelistv1) gives them. An older `ck` doesn't send this member; ask
`module list` then.

`unfinished` says what a setup left undone, at any later time, also after a restart of
the computer. The member is always there. An empty list says that `ck` looked at
everything and nothing is missing. `null` says that `ck` doesn't know: CortexKit isn't
installed, a setup or an update is working, or something couldn't be read, for example
because the service is stopped, and nothing else was found. The look starts programs of
the modules, so a program that asks often adds `--quick`: `ck` then doesn't look, and
the member is `null`. Each entry is
`{component:string, name:string, text:string, in_setup:boolean}`:

- `component` is the id that the [setup stream](#cksetupeventv1) uses for the same
  thing. Several entries can have the same one.
- `name` is what to call it, such as "Saved keys".
- `text` is plain text for a person: what doesn't work now. It names no command. Without
  `in_setup`, it also says where the person changes it.
- `in_setup` is `true` when another `ck setup --stream` takes it up. Otherwise, the person
  does it elsewhere.

| `component` | `in_setup` | What is missing |
|---|---|---|
| `core` | true | Setup was cut off in the middle, and nobody works on it any more. |
| `claustrum` | true | The Credential Vault isn't installed. |
| `claustrum` | false | The vault waits for its password since the computer started. The stream never takes that password. |
| `operator_prompt` | true | "Verify it's you" can't be asked, or only at this computer's own screen. |
| `operator_prompt` | false | It can't be asked because the account has no password, or because polkit isn't there. |
| `operator_prompt` | true | Programs may look into each other: commands get no saved keys, and Alfonso's window stays empty where it is installed. |
| `operator_prompt` | true | Agent Foundational Toolkit misses bubblewrap, and setup can install it on this system. |
| `operator_prompt` | true | Agent Foundational Toolkit misses PowerShell 7 on this Windows, and setup can install it with winget. Until then, CortexKit can't keep the commands of its Fonsos within their limits there. |
| `safety_level` | true | No safety level is in force, and nobody was asked for one. |
| `settings_protection` | true | Settings protection has never been on, and setup can turn it on. The cause code is `unfinished_settings_protection`. |
| `recovery_key` | false | This computer has no recovery key, a change of it isn't finished, or the person's computers keep different ones. The app makes the key. |
| `computer_added` | false | Another device of the person added this computer with a code, and nobody has pressed "Continue" here. An app runs `ck setup join --continue --json` at that press. Needs a `ck account` whose `status --json` has `added_not_used`. |
| `synapse` | true | Local AI Engine runs and has none of its search models. |

What a person has declined for good isn't in the list: a safety level that they were
asked for and left open, or Settings protection they turned off. Neither is what setup
can't change: a kernel without `kernel.yama.ptrace_scope`, and a service that runs as root.
Something that can't be read in time is left out, so an entry can be missing on a slow
computer, and most need the running service. The look asks nobody, changes nothing, and
starts no program that could open a window. More kinds can follow.

```json
{
  "component": "operator_prompt",
  "in_setup": true,
  "name": "Saved keys",
  "text": "Your Fonsos' commands can't use your saved keys."
}
```

### `ck.stack.result/v1`

`stack stop|start|restart [--timeout <secs>]`:
`{schema, ...Completion, degraded:[{name:string, detail:string|null}],
refusal:"presence_declined"|"presence_unavailable"|null,
login_start:"on"|"off"|"unknown"}`.
Stop waits for the daemon and roster processes to go away (default 70 seconds).
It also turns off login start, so the stop lasts across sign-out and reboot.
Start waits for the daemon and classifies the expected modules (default 120
seconds). Restart stops and then starts the stack; its timeout only applies to
the start leg and the stop leg has its own 70-second limit.
Exit 2 is a refusal; a start refusal may still remove a stale stopped
marker, reported in `marker_removed`. Exit 1 is a failure such as a survivor, an
unreachable daemon after starting, or an unhealthy module. Start lists modules
that were not health-checked at the deadline without failing on their account.
`causes` is on the report for `refusal` and `manager_error`, inside `roster_error`, and on each survivor row with a `reason`.

### `ck.upgrade/v1`

Review errors, approval and app holds, and an unavailable backup can carry
`causes` beside their existing reason or text.

`ck --json upgrade` (including `--check` without `--report` and `--dry-run`)
prints one object to stdout once the command has been accepted:

```text
{schema:"ck.upgrade/v1", backup:boolean, backup_bytes:number, left_stopped:[string],
 updates?:[{component:string, target:string, module_id:string|null,
            from:string, to:string, reason:string|null}],
 hub_step?:{status:"completed"|"skipped"|"failed", message:string},
 plan?:{digest:string, checked_at_ms:number, parts:[object],
        total_download_bytes:number,
        backup:{bytes:number, free_bytes:number|null, possible:boolean,
                reason:string|null},
        stays_off:[{module_id:string, name:string}],
        starts_again:[{module_id:string, name:string}],
        held:[object], asks:boolean, asks_again:boolean, note:string|null,
        in_place?:true,
        needs_approval?:[object]}|null,
 needs_approval?:[{module_id:string, name:string, code:string,
                   sentence:string}],
 not_running?:[{module_id:string, name:string, sentence:string}],
 still_to_do?:[{code:string, module_id:string, name:string, sentence:string,
                fix?:"upgrade"|"setup", part?:string}],
 error?:{code:string, sentence:string, plan_digest?:string|null,
         installed?:number, of?:number, run_id?:string}}
```

`backup` is true when the run recorded a backup or finished recovering a
previously recorded update. `backup_bytes` is the estimated backup size in
whole bytes, or zero if no estimate was made. A preview can report a nonzero
size with `backup:false`. Read the exit status for success or failure, not
`backup`. Prompts, progress and diagnostics go to stderr, not stdout.

`left_stopped` lists sorted module IDs. With `--dry-run`, it lists updated
modules that are off now and would stay off; after an upgrade, it lists
updated modules that were left off. It is empty when there are none or when
you run `--check`. A temporary stop does not survive a daemon restart.

`needs_approval` names modules whose new version the service won't start.
Settings protection is on then, and the new file isn't a CortexKit release that
this computer can check, or it is an older or withdrawn one. Such a module keeps
running its old version, the others are updated, and the exit status stays 0.
`sentence` is for the person. `code` is that of `stopped` in `supervisor.list`,
or `needs_service_update` for a module that needs a new version of the service
which stays out itself. With `--dry-run`, the list says what would happen, as far
as the signed release list tells: nothing is downloaded yet, so a file can still
turn out differently. After an upgrade it says what happened. The member is
absent when there is no such module, and for `--check`.

`not_running` names modules that didn't run before the update and don't after it
either, for example because this computer lacks something they need. The update
installs their new version and starts it, and if the trouble is still there, it
goes on with the next part. The exit status stays 0. A module that runs but
reports a failure or doesn't answer counts as well. `sentence` is for the person.
The member is absent when there is no such module, and for `--check` and
`--dry-run`. A module that ran before the update still has to become healthy and
[ready](setup-and-upgrade-contract.md), or the update fails.

In the recorded run and the stream's `end.upgrade`, `worse` is a list of part
ids, for example `["broca"]`. It compares the health before the first change
and at the end, after giving parts time to start. An update that changed
something can report `worse` even if it failed. An empty list means no part
got worse. The list excludes parts that someone switched off or that the
update removed or left stopped on purpose. The member is absent if health
couldn't be compared, nothing changed, the run was interrupted, or the command
was an undo. Older writers can also leave it out. Next to `worse`, newer
writers include `well_before`: the ids compared with their prior healthy state.
The service uses this list locally to follow health for ten minutes after the
update; the recorded `worse` is unchanged.

`updates` appears only for `--check`. It lists targets with a pending change;
an empty `from` indicates a target that is not installed yet. `module_id` is
`null` for a target without a supervised module. Check the exit status before
treating an empty list as meaning there are no updates.

`still_to_do` names additional work that is not required for the update to
succeed. It is absent when there is none. An entry does not mean that the update
failed and never changes its exit code. The `code` and `fix` values may include
values not listed here.
`fix: "upgrade"` means that CortexKit does the work itself: the service tries it
after a check, and again about an hour after a failure. An app needs no button for
it. With `fix: "setup"`, `part` names the Setup part that can help (`"cerebellum"`
for the Chrome extension). Without a recognized `fix`, only the person can act.
Show the complete `sentence`, also for an unrecognized `code`. Since `ck` 0.25.79 it
never names a command; the terminal adds one itself.

A check's `chrome_extension` entry only concerns the program already
installed; it doesn't announce a new version on its own. An update that will
replace the program may name the extension in its plan instead. After an
attempt, the entry is gone or says what still needs attention.
`still_to_do` is not part of what the plan digest approves. The plan's
download size still includes the extension archive when needed.

`plan` appears only for `--dry-run`. It is the review of an update for the app.
`digest` is the check report's `plan_digest`; pass it to
[`ck upgrade --stream`](#updates). `checked_at_ms` is when the release list was
read. The review answers from the list of the last check or run while that is
under ten minutes old. `parts` has the rows of the stream's `plan` line, plus
`notes_url` as in the check report. It is empty when everything is up to date.
If `backup.possible` is false, `reason` is a sentence for the person and only
`--no-backup` works. `stays_off` names parts that are off and stay off, and
`starts_again` those that start because the service restarts. `held` is the check
report's. `asks` is true when the person will be asked "Verify it's you" before
anything changes. That depends on this computer's `confirm_module_control`, which
only the safety level Locked turns on: an update installs only programs that
CortexKit has signed. `asks_again` is true when the question comes a second time,
after the service has restarted or handed over. Older versions of `ck` leave
`asks` out. `in_place` is there, and true, only when the update has a new version
of the service and the running service said just now that it can hand over to it.
Chats go on then: running answers aren't cut, and modules that can be carried
over keep running. Without the member, the service restarts, or the update has
no new version of it. If the service can't hand over after all, it restarts,
once. `needs_approval` has the rows
described above; their modules are in `parts` as well. `note` is a sentence to show, or
null: the last update stopped between two parts, and this one completes it first.

When nothing can be planned, `plan` is null, `error` says why, and the exit
status is 1. The codes are those of the check report. For `recovery_needed`, an
update or a setup was cut off, or an update ended by itself with a part left
undecided, and nothing can be planned until that is finished or undone. After an
update that ended by itself, the `sentence` is the one with which that run ended:

- `plan_digest` is the plan of the update that was cut off. Starting
  `ck upgrade --stream` with it finishes that update: the run first finishes or
  undoes the part at which it stopped, and then goes on if the plan is still the
  current one. Otherwise it ends with `plan_stale` and `recovered`.
- `plan_digest` is null when that isn't possible. The `sentence` then says what
  helps: setup's own "try again", or `ck upgrade` in a terminal. This is the only
  sentence that names a command.
- `installed` and `of` count the parts that the run called done and the parts in
  its plan. Parts that were done stay installed. Both are absent when the run
  left no file that tells.
- The answer has no facts about a backup. They need a plan. If the backup isn't
  possible, the run says so with `backup_not_possible` before it changes anything
  new.

`error` also appears without `plan` when `ck --json upgrade` finds that another
update runs: `upgrade_running` with its `run_id`.

On a Mac whose macOS is older than CortexKit supports, every form of the command but
`--undo` and `--last` has the `error` `macos_too_old` and the exit status 1, and
downloads and changes nothing. With `--check`, `updates` is empty then.

`hub_step` reports the automatic first-hub step after a successful upgrade,
or why it was skipped when a required module was missing or did not answer.
It is absent for previews and when no change is needed or the message bus
cannot verify that this computer has never linked to a hub. A failed hub step
includes a retry command in `message` and does not change the upgrade's exit
status. This step is outside `ck upgrade --undo`.

### `ck.upgrade.check/v1`

`ck --json upgrade --check --report` prints one JSON document and exits 0
whether the check succeeded or was unavailable. `--report` requires both
`--json` and `--check`; using it without either is a usage error. Without
`--report`, the JSON check still prints `ck.upgrade/v1`. The report check
reads the index at most once and does not download archives or apply updates.
It may fetch and cache release notes and keep the
[first kept release list](setup-and-upgrade-contract.md#update-checks-that-the-service-runs)
of an installation that has none.

```text
{schema:"ck.upgrade.check/v1", checked_at_ms:number,
 index:{state:"ok"|"unavailable", signed_at_ms:number|null,
        reason:{code:string, message:string}|null},
 plan_digest:string|null,
 updates:[{id:string, name:string, from:string|null, to:string,
           finish:string, notes_url:string|null,
           changelog?:{entries:[{version:string, published_at:string, notes:string,
                                 truncated?:true}], earlier_missing?:true},
           changelog_in?:"core"}],
 held:[{id:string, name:string, code:string}],
 still_to_do?:[{code:string, module_id:string, name:string, sentence:string,
                fix?:"upgrade"|"setup", part?:string}],
 app:{installed:string|null, staged:{version:string, sha256:string,
                                     verified_at_ms:number}|null,
      restart_needed:boolean}|null,
 unmanaged:[{id:string, name:string, version:string|null}],
 app_placement?:{version:string, sha256:string,
                 state:"waiting"|"placed"|"failed",
                 reason:string|null, at_ms:number,
                 error:{code:string, message:string}|null},
 apply?:{run_id:string, state:"running"|"succeeded"|"failed"|"interrupted", can_stop:boolean,
         result:string|null, reason:string|null, plan_digest:string|null,
         started_at_ms:number|null, finished_at_ms:number|null,
         error:{code:string, sentence:string}|null, sentence?:string}}
```

Keys without `?` are present, including nullable keys. `checked_at_ms` is the check's
time in Unix milliseconds. `index.signed_at_ms` is the verified index's signed
generation time, including when it is stale, or null when no verified time is
available. An unavailable check has a `reason`, empty `updates` and `held`,
and a null `plan_digest`. An `ok` check has `reason: null` and a digest even
when it has no updates. Readers should tolerate unknown fields at every level
and unknown `reason.code`, `finish`, and `held[].code` strings.

`updates` lists planned component replacements, Plexus catalog refreshes and a
new version of the app to download.
It is empty when there is only [`still_to_do`](#ckupgradev1), such as a Chrome
extension that needs repair beside an already-current program.
`id` is the component label; `name` is its name for people.
`from` is the installed version of the lowest-label program in the
component that reports a known version, or null if none does. `to` is the
index entry's `version`, falling back to its `release` tag. `finish` says what
must restart: the module (`module_restart`), service (`service_restart`), or
app (`app_restart`).

`notes_url` is `https://github.com/{repository}/releases/tag/{release}` when
the component's signed index entry has a `repository` matching
`^cortexkit/[A-Za-z0-9._-]+$` and a `release` matching `^[A-Za-z0-9._+-]+$`,
and neither the repository name nor the release is `.` or `..`. Otherwise it
is null. The check does not follow
the link or look up whether the page exists.

`changelog`, when present, lists verified Markdown notes, newest version
first, for `from < version <= to`. When `from` is unknown, it only lists `to`.
Each entry has the release's RFC 3339 publication date and `truncated: true`
when its Markdown was cut short.
`earlier_missing: true` means the file starts after the installed version or
the report trimmed older sections. The report retains at most ten versions per
row and at most 1 MiB of JSON for notes across all rows. To fit, it cuts the
oldest sections from rows with the most notes first, then omits whole changelogs
if necessary. It never omits an update row to make room for notes.
`changelog_in: "core"` directs a row that shares CortexKit's release to the
`core` row instead of repeating notes. Neither an absent changelog nor a missing
referenced row means nothing changed. Checks allow all notes fetches together
at most ten seconds; missing or invalid notes do not change the result or the
plan digest.

Apps should open the link only if the entire value matches
`^https://github\.com/cortexkit/[A-Za-z0-9._-]+/releases/tag/[A-Za-z0-9._+-]+$`
exactly and neither path segment is `.` or `..`: HTTPS on `github.com`, with
no port, userinfo, query or fragment.
Open it in the system browser, never inside the app. For any other value,
including null, hide the release notes button.

`held` names components with skipped targets, with the same `id` and `name` as
update rows. Each component appears at most once, with the first applicable
code: `target_refused`, `declared_unavailable`, or `version_unknown`. The app has
`app_needs_newer_system` when an earlier update found that this version can't run
on this computer. A held
component can still have an update row if another target can be updated.

`plan_digest` is the lowercase hex SHA-256 of RFC 8785 canonical JSON for
`{schema:"ck.upgrade.plan/v2", rows}`. Unlike `updates`, which follows the run,
the digest rows are sorted by `id`, with the Local MCP Servers row first.
They contain `{id, from, to, finish, targets}`. Each target is `{label, sha256}`
with its signed archive hash, sorted by label. The targets cover replacements,
a new version of the app
and Plexus catalog refreshes (including a refresh of an already current
catalog), not companion removals. The rows exclude display names and release
notes links. The digest also excludes the list as a whole: from core 0.25.64 on, a
renewed list with the same versions and files for these rows gives the same
digest. Before, every release of any part changed it. Also excluded are check time, held entries, app observations,
unmanaged entries, and the optional work in `still_to_do`.

`app.installed` comes from the installer manifest or is null if ck has not
installed Desktop. `app.staged` is a new version that `ck upgrade` downloaded and
that waits until the app is closed, or null. It has the `version`, the archive's
`sha256` and the time it was verified. `restart_needed` is true exactly while one
waits, and `updates` has no row for that version. `app_placement` is the last
result of keeping or placing a version, with the codes of
[`ck.app.place/v1`](#ckappplacev1) in `error` for `failed`. With the code
`app_needs_newer_system`, `error` also has `needs_glibc`, the version that the app
needs, and `ck upgrade` doesn't download the same file again until this computer
has that version. Its `reason` says why
a version waits at the moment of this report: `app_running`,
`app_state_unknown`, `busy` or `placing`. It is null when nothing is in the way
and for the other states. `app_placement` is absent if there is none.

`apply` is the newest run of `ck upgrade`, whoever started it, and absent if there
is none. Look at `result` and `reason` first: `state` is `failed` also when the
person said no or closed `ck` at its question in a terminal (`result:
"nothing_changed"`, `reason: "not_approved"`, `error: null`). `result` has the values of the stream's last line and is null
while the run goes on and when it was interrupted. `reason` is `up_to_date`,
`not_approved`, `app_needs_newer_system`, `stopped` or null. For `result: "stopped"`,
`sentence` is the same as the last line of the stream and `error` is null. A reader
of an older run record treats a missing `can_stop` as false. `error` is the run's last `error` line, with `recovered`
where that has it. `ck` asks the service for a fresh check at the start and at the
end of every run, so `updates.status` shows both at once.

`unmanaged` lists unowned entries found at the
installer's program destinations, including uninstalled components. Its `id`
is the program label, `name` is the component name, and `version` is always
null because these programs are not run. These observations do not depend on
index availability. An unreadable or corrupt inventory leaves `app` null
(unknown) and `unmanaged` empty.

The unavailable reason has a machine-readable `code` and a human-readable
`message`. Use the code, not the message, to distinguish failures:

| `index.reason.code` | Meaning |
| --- | --- |
| `discovery_failed` | Inventory or installed targets could not be read. |
| `check_refused` | The ownership or planning checks refused to proceed. An ownership refusal happens before fetching the index, so `signed_at_ms` is null. |
| `service_not_installed_by_setup` | The plan would replace the service, but Setup did not install it. Its installed or running build report lacks a valid `build_git_sha` or `build_lock_digest`. The reason includes `causes` and `retry: false`. A plan that leaves the service in place is not blocked for this reason. |
| `service_definition_edited` | The plan would touch the CortexKit service definition, but somebody edited it. The reason names the file and includes `causes` and `retry: false`. |
| `offline` | The index could not be reached in the check's time budget. |
| `index_stale` | The index is verified but too old. |
| `signature_invalid` | The index signature did not verify. |
| `index_invalid` | The index is malformed or otherwise invalid. |
| `unsupported_platform` | The planner does not support this platform. |
| `macos_too_old` | This Mac's macOS is older than CortexKit supports. The list isn't read, so `signed_at_ms` is null. `message` is a sentence for the person. |
| `release_incomplete` | The release is missing a required asset. |
| `recovery_needed` | An update or a setup was cut off. The reason also has `plan_digest`, `installed` and `of`, as in [the review](#ckupgradev1). |
| `busy` | Another `ck` is in the middle of changing the installation. |

The [daemon control API](control-plane.md#update-checks) also uses this schema
and can report failures of the check process itself. See the
[update vectors](../vectors/updates-v1/README.md) for examples.

### `ck.upgrade.last/v1`

`ck --json upgrade --last` prints one object and changes nothing:

```text
{schema:"ck.upgrade.last/v1", run:object|null, app_placement:object|null}
```

`run` is the newest run of `ck upgrade`, the same object as `apply` in the
[check report](#ckupgradecheckv1), and null if none has run. `app_placement` is
the report's member of that name. Without `--json`, `ck upgrade --last` prints one
sentence.

### `ck.upgrade.undo/v1`

`ck --json upgrade --undo [--list | --forget]` prints one object to stdout,
including when the operation is refused:

```text
{schema:"ck.upgrade.undo/v1", action:"undo"|"list"|"forget",
 updates:[Update], restored:[string], error:{code:string, message:string}|null,
 waiting_app?:string, waiting_app_removed?:string, app_unchanged?:string}

Update = {id:string, title:string, finished:number|null, state:string,
          modules:[string], stores:[{path:string, snapshot_time:number}]}
```

`finished` and `snapshot_time` are Unix milliseconds; `finished` is null if
no finish time is recorded. `state` describes the update before the action:
`open`, `recording`, `interrupted`, `reverting` or `revert-interrupted`.
`list` returns candidates newest first and succeeds with `updates:[]` when
there are none. `undo` reports the selected update and paths restored;
`forget` reports the selected update and any older open updates it closes.
Undo discards writes made to a store since its snapshot and does not put
back vault grants and keys, the message bus's trust files, or the hub choice.

`waiting_app` appears only in `list`: the version of Alfonso that is downloaded
and is installed when Alfonso closes. When `undo` deletes the download brought
by the selected update, `waiting_app_removed` names that version. If that
version is already installed, undo leaves it in place and names it in
`app_unchanged`. Older update records may not identify the version they brought.
An update that brought only Alfonso has no entry in `updates`, because none of
the installed files changed. While its version waits, `undo` leaves `updates`
and `restored` empty. Nothing restarts and nobody has to confirm it. The next
`undo` then concerns the update before it.

Once the person has agreed, `undo` runs in a process of its own and goes on when
the command that started it ends. After Ctrl-C, the command prints nothing to
stdout and exits 130.

Exit 0 means success (`error:null`); exit 2 means refusal. `none_open`
means there is no open update to undo or forget. If CortexKit has already
deleted the old programs of the newest update, `message` says so. `refused` covers other
failures, including an interrupted undo. Check `restored` for any paths
reported before a failure. Neither JSON mode nor a flag bypasses
confirmation. Prompts and diagnostics stay off stdout. Usage errors are
reported to stderr before the command runs.

### `ck.restore.event/v1`

Released versions of `ck` still refuse `ck restore`. This is the format for
versions that offer it.

`ck restore --plan --backup <id> --stream` prints a `plan` event with the
canonical `plan` object and `plan_sha256`, then an `ended` event with outcome
`planned` and `changed: false`. A refusal has an `ended` event with causes
instead of a plan. When a part supplies a sentence for its refusal to describe
what would be lost, this event also has its `code` and the cleaned `sentence`.
The preview does not open or confirm a restore. If the lost
computer is still in the account, the plan has its entry in `lost`, and only
starting the restore is refused.

The Credential Vault's row in `plan.modules` has an optional
`warning: {code: "no_recovery_key", sentence: string}`. It appears when the
backup contains the vault's store but has no recovery entry for it. The
sentence is the same as in the terminal preview: "This backup has no recovery
key, so your saved sign-ins and keys can't be brought back, nor chats that ran
on Model Runner. You sign in again afterwards. Everything else comes back."
This does not say whether Backup and Restore itself needs a key to open the backup.

Neither `--json` nor `--stream` prompts for a recovery key. If the backup needs
one, the planning stream stops with the `needs_recovery_key` or
`recovery_key_wrong` cause and `changed: false`. `--list --json` reports the
refusal on stderr and exits with status 1. Run `ck restore` in a terminal to
enter the recovery key, or [give it from an app](#restore-keys). It never appears
in JSON or stream output.

If the vault's part of a restore needs an earlier recovery key,
`ck restore --status --json` passes on the vault's cause `recovery_key_earlier` with
`needs_key_id: {id}`, or without that value if the backup doesn't say the ID.
Run `ck restore --continue <run>` in a terminal to type the key or to go on without it.

A running restore has no stream of its own. Whoever shows one reads
[`restore.watch`](control-plane.md#restore-runs). `ck restore --status [<run>] --json`
prints one [`restore.status`](control-plane.md#restore-runs) object without `op`.
Its `run` is the current restore, a summary from `recent` when that is the
selected restore, or `null` when there is no restore. Giving an unknown restore
ID reports an error. This command never starts, resumes, or confirms a restore.
`ck` keeps a private journal of
its file moves in `restores/<run>.jsonl` under the installation root. It is no
interface, and no line in it authorizes a step.

See [example streams](../vectors/ck-restore-v1/README.md).

### Restore keys

In builds that offer [restore runs](control-plane.md#restore-runs), an app
gives the vault its answer through `ck`. Do not start the vault helper directly.

| Command | When to use it |
| --- | --- |
| `ck restore --key-stdin` | Give the account's recovery key for `needs_recovery_key` or `recovery_key_wrong`, before listing or planning, or for a stopped run. |
| `ck restore --key-stdin --run <run>` | Give an earlier recovery key for a run with `recovery_key_earlier`. |
| `ck restore --without-key --run <run>` | Go on without the saved sign-ins and keys when a run needs an earlier key. |

For `--key-stdin`, pipe the 24 words as UTF-8 and close the pipe. Space around
the words and line breaks between them are fine. Empty input, invalid UTF-8, or
input longer than the secret buffer are refused as `recovery_key_wrong`.
Keep the words out of arguments, environment variables, files, and logs.
Terminal input is a usage error; use `ck restore --continue <run>` in a terminal.

`--json` is optional and has no effect. These commands do not prompt. They
print exactly one JSON line on stdout and nothing on stderr, except for usage
errors, which are reported on stderr and exit 2.

- Exit 0: `{"schema":"ck.restore-key/v1","result":"accepted"}`.
- Exit 1: `{"schema":"ck.restore-key/v1","result":"refused","code":"…","message":"…","causes":[…]}`.
  The `message` is for the person, and `causes` has the same shape as for
  [restore runs](control-plane.md#restore-runs). If there are no causes, the
  member is omitted. If the vault names the wanted key in its refusal, `key_id`
  is its public ID; otherwise this member is omitted.

Refusal codes are `recovery_key_wrong`, `needs_sign_in`, `vault_locked`,
`recovery_not_set_up`, `recovery_other_key`, `recovery_uses_old_code`,
`recovery_incomplete`, `recovery_unreachable`, and `recovery_unavailable`.
For `recovery_key_wrong`, ask the person to check the 24 words for typos.
For `recovery_other_key`, the words are a valid key for something else. Tell
the person to keep them and look for the wanted key. For an earlier key, the
run's `recovery_key_earlier` cause in `restore.status` or `restore.watch` has
the wanted public ID in `values.needs_key_id.id`. A backup may not name the
key. In that case the value is absent.

Giving an answer does not start or resume a restore. After `accepted`, repeat
`--list` or `--plan`, or call `restore.resume {run}`. The vault forgets an
accepted key when it restarts, and after half an hour without a restore. If the list, plan or resumed run asks for the
account's recovery key again, ask the person for it again and send it before
retrying. Do not keep the words for a later retry.

For an earlier key, a restart can leave the vault unable to take either answer
until the step runs again. If the command returns `recovery_unavailable`,
resume the run once and wait for `recovery_key_earlier` before asking again.
If the run asks for the earlier key again after an `accepted` reply, it still
needs that key: `accepted` does not mean the backup has opened.

See [example answers](../vectors/ck-restore-key-v1/README.md).

### `ck.window.result/v1`

Only appears inside `ck.doctor.report/v1` as `fix.result`, not as a top-level
command result. The shape is `{schema, ...Completion, window:string|null, outstanding:[{index:number,
kind:string, target:string}], warnings:[string]}`. `outstanding` lists steps
without a durable undo mark, by one-based index.

Revert also reports `outcome:"reverted"|"refused_before_change"|"stopped_part_way"`
and `degraded:[{name:string, detail:string|null}]`. When a window was resolved,
`steps_total:number` counts all recorded steps and `steps_undone:number` counts
their durable undo marks, including marks from earlier attempts. Both counts
are omitted when no window was resolved. Read `outcome`, not the message:

| `outcome` | Exit | Meaning |
| --- | --- | --- |
| `reverted` | 0 | The window was marked reverted; unhealthy or unchecked modules are reported but do not fail the revert. |
| `refused_before_change` | 2 | This attempt changed no target. If it had stopped the stack, for example because one module didn't end, it started the stack again and `message` says how that went. |
| `stopped_part_way` | 1 | Revert started but did not finish; rerunning it resumes the interrupted revert. |

## Shared nested records

- **Completion**: `exit:number`, `survivors:[Survivor]`, `unhealthy:[string]`,
  `not_health_checked:[string]`, `restored:[string]`, `marker_removed:boolean`,
  `daemon_unreachable:boolean`, `daemon_past_bound:boolean`,
  `relaunched_pid:number|null`, `manager_error:string|null`,
  `roster_error:RosterError|null`, `message:string|null`. All these keys are
  present; inapplicable arrays are empty, flags false and nullable values null.
- **Survivor**: `{name:string, pid:number, start_time:number|null,
  executable:object|null, state:"alive"|"indeterminate",
  reason:"identity_unreadable"|"executable_changed"|"container_unproven"|null}`.
  `executable` is the recorded platform file identity when known. `reason` is
  null for `alive`.
- **RosterError**: `{kind:"unreadable"|"malformed"|"unknown_version",
  version:number|null, message:string}`. Only `unknown_version` carries a
  version.
- **Module**: required `module_id:string`, `state:string`,
  `enabled:boolean`, `live:boolean`, `protocol:"subc"|"none"`, `health:string`,
  and nullable `last_probe_ms:number|null`. Optional fields include
   `waiting_for_previous_pid`, `next_retry_at_ms`, `configured_enabled`, `admission_refused`,
  `launch_nonce_env`, `launch_nonce_source`, `pending_reload`, `last_exit_code`,
  `last_exit_signal`, `last_exit_ms`, `last_exit_kind`, `restart_count`,
  `max_restarts`, `lifetime_restarts`, `spawn_generation`, `restart_window_secs`,
  `drain_timeout_ms`, `restart_backoff_ms`, `restart_max_backoff_ms`, `resources`.
  Counts, PIDs, milliseconds and seconds are numbers; enablement/nonce flags
   are booleans. `pending_reload` and `resources` are described below.
   `admission_refused` is an open reason string. `registration_channel_unsupported`
   means a gated module lacks the required support declaration.
   `launch_nonce_pipe_prepare_failed` means the daemon could not reserve the Windows
   nonce pipe; `launch_nonce_pipe_serve_failed` means it could not start delivery
   before resuming the suspended child. See the daemon log for the underlying error.
- **Health**: `module_id:string`,
  `status:"ok"|"degraded"|"failing"|"unresponsive"|"unknown"`, optional
  `detail:string`, nullable `metrics:JSON|null`, `consecutive_failures:number`,
  `late_answer_count:number`, optional `last_late_answer_latency_ms:number`,
  nullable `last_action` and `last_action_ms`, optional `last_probe_ms:number`.
- **catalog_entry**: `{module_id:string, ready:boolean,
  not_ready?:{reason:string,capability?:string}, module_version?:string,
  roles:[role], control_ops:[string], capabilities?:capabilities,
  self_signals?:[self_signal], events?:[event], rich_ui?:rich_ui,
  operation_delivery?:{[operation:string]:string},
  operation_payload?:{[operation:string]:{max_bytes:number}},
  flow_operations?:[string],
  role_declarations?:{[role:string]:object},
  hooks?:[hook]|{malformed:string}, nonce_verified?:boolean,
  hosts_third_party_code?:boolean, effective_declarations_digest?:string,
  effective_declarations?:{[provider:string]:object}}`.
  The `role`, `capabilities`, `self_signal`, `event`, `rich_ui` and `hook` shapes are
  described below. An older daemon that omits `ready` is shown as `ready:true`.
  Empty operation/role maps and false `nonce_verified` are omitted.
  `operation_delivery` recognizes `"watch"`; other string values are retained.
  `flow_operations` lists the operations served to flow-scoped calls; absent
  means unknown, not none (see docs/scopes.md).
  Role-declaration object contents belong to the declaring module.
  `effective_declarations` is returned only for a module-filtered catalog read;
  see [Provider declarations for paired devices](control-plane.md#provider-declarations-for-paired-devices).
- **Provenance**: `daemon` carries
  `{daemon_build:{build_git_sha?:string,build_lock_digest?:string},
  daemon_observed:{pid?:number,started_at_ms?:number,running_image:object}}`.
  Each `module_provenance` record is `{module_id:string,
  module_declared:{status:"reported",build:object}|{status:"unverifiable"},
  daemon_observed:{launch_nonce_source?:string,pid?:number,spawned_at_ms?:number,
  spawned_from?:string,running_image:object}}`.
  Build fields include optional `build_git_sha`, `build_git_sha_absence_reason`,
  `build_lock_digest`, `wire_crate_version`, `store_schema_version`,
  `launch_nonce_source`. Running-image evidence retains its method/status
  tags, platform-specific fields and unavailable reasons. No digest is invented
  for a platform that reports file identity instead.

#### Catalog roles and declarations

Each `role` object in a catalog entry's `roles` array has one of these shapes,
selected by its `role` field:

- `{role:"tool_provider", tools:[{name:string,description?:string,
  execution_mode:"pure"|"mutating"|"unfenceable",schema:JSON}],
  identity_scope:["session"|"project"],
  concurrency:"serial"|"module_managed"|"stateless_parallel",
  emits_push:boolean, sub_supervises:boolean}`.
- `{role:"pipeline_stage", stage:"transform"|"codec"|"auth",
  applies_to:{provider:string,model:string}, interface:string,
  declares_frozen_floor:boolean, needs_signals:[string], conformance_class:string}`.
- `{role:"management_surface", operations:[{name:string,kind:"query"|"mutate",
  description?:string}], config_schema:JSON,
  observability:[{name:string,kind:"snapshot"|"stream"}],
  identity_scope:["session"|"project"],
  concurrency:"serial"|"module_managed"|"stateless_parallel"}`.
- `{role:"internal_service", service_id:string, transport:"bulk",
  agent_facing:boolean, operations:[string]}`.

Each `identity_scope` item is either `"session"` or `"project"`. A tool's
`schema` and a management surface's `config_schema` are module-defined JSON
values, distinct from the top-level version string.

The remaining catalog declarations are:

- `capabilities`: `{provides:[string], requires:[{capability:string,
  need:"required"|"optional"}], must_never_reach:[string]}`.
- Each `self_signal` in `self_signals` is `{name:string,kind:string,
  effect:"observe"|"mutate",anchored_to:JSON,cadence?:object,
  domain?:string,note?:string}`. Known `kind` values are `keepalive`, `busy`,
  `poller`, `cron`, `sweep`, `watchdog` and `heartbeat`; other strings are
  retained. `anchored_to` is `"fixed_interval"`,
  `{"event":{"event":string}}`, or `{"health_gauges":{"gauges":[string]}}`.
  `cadence` is `{"literal":{"interval_ms":number}}` or
  `{"derived":{"source":string}}`.
- Each `event` in `events` is `{name:string,version:number,headers:[string],
  summary?:string}`.
- `rich_ui`: `{schema:string,manifest_digest:string,bytes:number,chunks:number}`.
- Each `hook` in `hooks` is `{hook:string,phase?:string,ops?:[string],
  tools?:[string],reads_structured?:boolean,on_unavailable?:string}` with any
  member that a newer module declares. `{malformed:string}` in place of the list
  means that it can't be read, and why. See
  [What a module declares about chats](control-plane.md#what-a-module-declares-about-chats).

#### Pending reload and running images

`pending_reload` is `{path:object,image:object,spec?:object}`:

- `path` is `{status:"match"}`, `{status:"mismatch",configured:string,
  spawned_from:string}`, or `{status:"unavailable",reason:string}`. Known
  unavailable reasons are `not_running` and `spawned_path_unavailable`.
- `spec` is `{status:"match"}`, `{status:"mismatch"}`, or
  `{status:"unavailable",reason:string}`. Known unavailable reasons are
  `not_running` and `spawned_spec_unavailable`.
- `image` is `{status:"match",evidence:image_evidence}`,
  `{status:"mismatch",running:image_evidence,disk:image_evidence}`, or
  `{status:"unavailable",reason:string}`. Provenance's `running_image` uses
  these same shapes.

An `image_evidence` object is one of
`{method:"linux_proc_sha256",digest:string}`,
`{method:"linux_spawn_inode",device:number,inode:number}`,
`{method:"macos_spawn_inode",device:number,inode:number}`, and
`{method:"windows_spawn_file_id",volume_serial_number:number,file_id:[number]}`.
`linux_spawn_inode` stands for a Linux program that hides its file from other
processes, as the Credential Vault does. The service then compares the file it
recorded itself when it started that same process with the file on disk now.
This says which file runs, not that nobody wrote into that file since, and a
byte-identical copy put in its place counts as another file. Without such a
record the image stays `unavailable`.
The Windows `file_id` has 16 byte values. Unknown agreement statuses and
evidence methods retain their JSON fields rather than being relabeled.

`resources` is `{status:"measured",memory_bytes:number,memory_kind:string,
swap_bytes?:number,cpu_user_ms:number,cpu_system_ms:number}` or
`{status:"unavailable",reason:string}`. Known `memory_kind` values are
`phys_footprint`, `resident_set` and `windows_working_set`; known unavailable
reasons are `not_running`, `unsupported_platform`, `unreadable` and
`process_identity_unconfirmed`.

## Errors and compatibility

ckni errors are `ckni: <code>: <message>` on stderr, followed by a next-step
line when available. They are not JSON success envelopes. Exit codes are 2
for usage/config errors, 3 for daemon discovery/connection errors and 1 for
other failures. A decoded refusal preserves its code, such as
`fed_not_authorized`; reports that already rendered their error get no extra
line. External faces retain their own exit codes. `ck --json` output keeps its
existing bytes and shapes, including when run on a terminal.
A nonzero completion report is still a JSON report on stdout, not an error envelope.
