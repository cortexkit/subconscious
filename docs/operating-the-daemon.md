# Operating the daemon

Day-to-day commands for looking at the daemon and its modules, reading their
logs, and restarting, stopping and reconfiguring them. Every command accepts
`--json` for machine-readable output and `--subc <file>` to talk to a daemon
other than the one the connection file names. Run `ck <domain>` with no verb
for that domain's help.

Exit codes for `ck module` verbs: `1` means the operation was refused or
failed; `4` means a mutating operation timed out and its outcome is unknown,
so check state before retrying (`MODULE_HELP` in `crates/subc-core/src/bin/ck.rs`).

## 1. Is everything running?

```sh
ck                    # dashboard
ck daemon             # daemon version, uptime, connection info
ck module list        # every supervised module with state and health
ck module status aft  # one module in detail
ck health             # cached one-line health per module
ck health aft         # a fresh health.check probe, with headline metrics
ck health aft --verbose
```

`ck module list` shows the supervised roster: what the daemon spawned. `ck
catalog` shows the registry: everything registered on the wire, including
modules the daemon did not start. A harness waiting for a module to come up
should poll `ck catalog <id>`, which exits `1` until the module is registered.

A health of `unknown` means the module does not serve `health.check`, not that
it is unhealthy.

If the daemon does not answer at all:

```sh
ck daemon triage      # reads only the run directory; never contacts the daemon
```

## 2. Logs, stderr and exits

```sh
ck module logs aft                 # merged module, plugin, stderr and daemon logs
ck module logs aft -n 500 --since 30m --level warn
ck module logs aft -f              # follow across rotation; waits for a log that does not exist yet
ck module stderr aft -n 50         # retained stderr lines
ck module terminals aft            # retained process exits, across daemon restarts
```

Log files are under `<data home>/cortexkit/run/logs/` (the daemon's own
`subc.<YYYY-MM-DD>.log` and each module's captured `<id>.stderr.log`) and in
each module's own data directory. See [`logging.md`](logging.md) and
[`data-model.md`](data-model.md).

Log file names and timestamps use UTC (the `Z` suffix), so a file's date can differ from your local date.

## 3. Restart, stop and start a module

```sh
ck module restart aft                  # drain in-flight requests, then restart
ck module restart aft --drain-ms 5000  # wait at most 5 s for in-flight requests
ck module restart aft --now            # do not wait; for a wedged module
ck module restart aft --swap           # blue/green; needs overlap: "safe"
ck module stop aft                     # disable and stop in the running daemon only
ck module stop aft --for-update        # stop to replace its program; callers wait for it
ck module stop aft --for-update --within 5m  # the same, telling callers to wait at most 5 minutes
ck module start aft                    # enable and start in the running daemon only
```

`--for-update` stops the module as a restart does, so it can finish long work
first and open connections are told that it comes back. While it is down, callers
that try to reach it are told the same, so they wait instead of treating it as
gone. The window is 10 minutes unless `--within` names another, and at most 30
minutes. `ck module start` ends it. If the module is not started in time it stays
stopped, callers are told it is gone, and the daemon log has a warning naming it.
The window does not survive a daemon restart. `ck module list` and `ck health`
show such a module as `stopped for update (until HH:MM)`. A daemon that does not
offer this refuses the flag; use a plain `ck module stop` there.

A restart closes every route to the module. Clients see `route.closing` and
`route.closed` and reopen; a request that was in flight when the route closed
has an unknown outcome. If you restart the module that carries your own
session (for example the module that runs your shell), the command itself
loses its reply even though the restart succeeds; see
[`restarting-the-module-that-serves-you.md`](restarting-the-module-that-serves-you.md).

Verify with `ck module status <id>` and `ck health <id>`, which open a fresh
connection.

To reverse `stop`, run `start`. Both `start` and `stop` change only the running
daemon's memory, never `subc.jsonc`. The file is the source of truth: a daemon
restart or any `ck module rescan`, by anyone, applies the configured `enabled`
value again for every module, even if only a different module's entry changed.
To keep a module running, set `"enabled": true` in its configuration; to keep
it stopped, set `"enabled": false`. Start and stop print a reminder when their
result differs from the file. `ck module list` and `ck module status` mark that
difference as `running (config: disabled)` or `stopped (config: enabled)`.
A module that hit its crash budget stays down
until `ck module start` or `ck module restart`.

### Module-control approval for setup and upgrade

With `confirm_module_control: true` (the Locked preset), restart, stop, start,
swap, reload and applying rescans require Verify it's you on the computer, even
when `privileged_operator_prompt` is `log`. Rescan previews do not ask. A
`ck doctor` repair that stops and starts a module can ask twice. If this computer
can't show the Verify it's you prompt, these operations fail with
`operator_presence_unavailable`; the desktop app and phone cannot substitute
for it.

Non-preview `ck setup` and `ck upgrade` check once on their owner-local
connection before changing a running installation. When approval is required,
it covers only module-control operations on that connection, for up to 30
minutes or until it closes. Each covered operation is audited. If the grant
expires or the daemon restarts mid-run, the command checks again before its
next module-control operation. This grant does not cover settings changes or
an in-place daemon upgrade, which always asks separately.

If the stack is stopped and the setting requires approval or cannot be read,
the command tries to start the installed daemon first. That is a normal start:
it also starts enabled modules. If approval is then declined or unavailable,
the command stops before making any other change and reports that it started
the daemon and its configured modules. On a fresh install, or if the installed
daemon cannot be started early, the check comes after installation steps, when
the command first connects and before its first module-control request. With
the setting off there is no early start. Older daemons that do not support
the check are treated as not requiring it.

A decline or unavailable check exits nonzero and prints the command to rerun.
If it happens after work has already been done, the failure report identifies
completed steps. This refusal is separate from the safety-level choice at the
end of setup.

## 4. Change the configuration

First check whether the daemon is stamped:

```sh
ck config status
```

An **unstamped** daemon keeps the existing file workflow, with a warning that
configuration changes have not been gated. Edit
`<config home>/cortexkit/subc.jsonc`, then:

```sh
ck daemon lint                 # check the config and manifests offline
ck module rescan --dry-run     # show what would change
ck module rescan               # apply it
```

An unstamped rescan adds new modules, retires modules removed from the file (stopping
them), and applies changed launch settings at each module's next spawn and
health settings at once. Drain timeout edits apply to the next drain, without
changing the budget of a drain or swap already in progress. Some settings apply
only when the daemon restarts, and rescan reports them as `restart_required`:
`port`, `storage`,
`admission_facts_carrier_module_id`, `admission_facts_targets`,
`scope_authority_owners`, `flow_scope_authority_owners` and `privileged_operator_prompt`
(`RestartRequiredSection` in `crates/subc-daemon/src/daemon_config.rs`). An
edit to a running module's `restart` block also waits for the next daemon start.

`flow_scope_authority_owners` lists the module ids with the narrow flow-scope
authority defined in `docs/scopes.md`. Its default is `["basal"]`, the automations
module; an explicit list replaces the default. A module may not appear
in both authority lists; config load refuses an overlap and names the module.

### Safety levels and live daemon settings

The live settings of the CortexKit service belong to the built-in settings id
`daemon`, not to `subc.jsonc`. Their user file is `<config home>/cortexkit/daemon.jsonc`.
Workspace and project files cannot set them. Inspect the active settings with
`ck config show daemon`. A safety level sets the six approval settings below, and
their defaults match Balanced. No level touches `question_details` or `proxy`.

| Setting | Default | Open | Balanced | Careful | Locked |
| --- | --- | --- | --- | --- | --- |
| `settings_changes` | `prompt_loosening` | `no_prompt` | `prompt_loosening` | `prompt_always` | `prompt_always` |
| `confirm_update_undo` | `false` | `false` | `false` | `true` | `true` |
| `confirm_module_control` | `false` | `false` | `false` | `false` | `true` |
| `routine_actions` | `app_only` | `no_prompt` | `app_only` | `app_only` | `prompt` |
| `screen_reader_actions` | `one_check_per_window` | `one_check_per_window` | `one_check_per_window` | `one_check_per_window` | `check_each_action` |
| `dangerous_from_terminal` | `prompt` | `prompt` | `prompt` | `prompt` | `refuse` |

- **`settings_changes`** governs explicit settings edit plans on a stamped
  store. `prompt_loosening` skips the check only for tightening-only plans from
  an attested desktop channel; the terminal still asks for approval.
  `prompt_always` also asks the desktop app, except for a tightening-only
  preset plan applied there unchanged. `no_prompt` waives the check for
  eligible user-layer-only plans, including from the terminal; project and
  workspace edits keep the `prompt_loosening` rule. Desktop-only plans still
  require the desktop app. Hand edits still make approval cards, and stamp,
  unstamp, rollback, recovery, capture plans and changes to program admission,
  declarations, `subc.jsonc` or the policy root keep their normal checks.
  Changing `settings_changes` itself follows the value in force before the edit.
- **`confirm_update_undo`** controls the local check before `ck upgrade --undo`.
  The command skips it only if the installed daemon reports a valid active
  `false` over the owner-local connection. A pending hand edit does not count.
  If the daemon cannot be reached or the value cannot be read, undo asks. A
  decline stops the undo. The [minimum daemon version](#safety-level-limits)
  applies independently of this setting.
- **`confirm_module_control`** requires Verify it's you for state-changing
  module control, independently of the legacy prompt mode. When `false`, the
  legacy `privileged_operator_prompt` policy applies. See
  [Module-control approval for setup and upgrade](#module-control-approval-for-setup-and-upgrade).
- **`routine_actions`** controls the audited confirmation shortcut. `app_only`
  allows it for declared confirmation operations on trusted desktop app and
  phone routes. `no_prompt` extends it to `ck` and other Direct callers, but
  only for operations explicitly declared routine by their module.
  Module-opened routes do not get the shortcut. `prompt` disables it on all
  routes and for privileged daemon requests, but doesn't turn a legacy
  log-only action into a prompt or change presence requests to paired devices.
- **`screen_reader_actions`** controls the local check before writes invoked
  through the accessibility interface in Alfonso Desktop. With
  `one_check_per_window`, the person can approve reusing a check for up to
  15 minutes. The app keeps that period in memory and ends it on lock, sleep,
  user switch, quit, or disconnect. `check_each_action` is tighter: the app
  needs a fresh check for every such action, even if it requests reuse.
- **`dangerous_from_terminal`** controls operations not declared eligible for
  the confirmation shortcut. `prompt` lets them ask from any permitted route.
  `refuse` blocks them from `ck` and module-opened routes other than eligible
  paired device routes, returning
  `operator_presence_unavailable` with reason `app_only` without showing a
  prompt. Use the local desktop app or a paired device instead. This includes
  enrollment: pairing a computer or phone from the terminal is refused at
  Locked.

- **`question_details`** (`true` or `false`, default `false`) decides only what
  "Verify it's you" and the reviews of the service's own questions show, on this
  computer and on a paired phone. By default they name the program that asks by
  its path, without the checksum of a new program and without process numbers.
  `true` shows both again. The audit and the logs always hold both. The
  fingerprint of a policy trust root and the check code of a review are shown
  either way, because you compare them.

- **`proxy`** names the proxy that CortexKit's parts take to the internet:

  ```jsonc
  "proxy": {
    "address": "http://proxy.example:8080", // http:// or socks5://, with a port
    "direct": ["intranet.example"]          // servers that go direct, as in NO_PROXY
  }
  ```

  The daemon reads it at every module start and sets `HTTPS_PROXY`, `HTTP_PROXY`
  and `NO_PROXY` for the module, also with `protocol: "none"`. On macOS and Linux it
  sets the lower-case spellings, too. It takes `ALL_PROXY` and `all_proxy` away.
  `NO_PROXY` is `localhost,127.0.0.1,::1,.local` and then `direct`. This wins over
  what the daemon itself inherited. A variable in the module's own `env` in
  `subc.jsonc` wins over both; the other spelling of that variable is then taken
  away. Without an address, modules inherit what the daemon has.

  A change counts for each module at its next start, so `config.apply` answers
  `restart_required: true`; `ck stack restart` restarts them all. The daemon itself
  needs no restart. Its log names the address once per change.

  An address with a name or password is refused (`value_invalid`), and so are
  another scheme, a missing port, a path and spaces. `direct` takes names, endings
  such as `.example`, addresses and ranges, at most 100 entries of at most 253
  characters. `*` is refused: leave the setting out instead. With a value that can't
  be used, the daemon starts without the setting, or keeps the last approved one.
  Its log and `ck doctor` say so.

  No change of `proxy` counts as tightening, not even taking it away. So with
  Settings protection on, each one asks, unless `settings_changes` is `no_prompt`:
  a level that applies settings changes without asking covers this one, too. The
  question shows the whole setting. One that is too long for it, more than 140
  characters, needs the review in Alfonso. A proxy in this file also keeps Settings
  protection from going on by itself; `ck config protect on` asks once and names it.

  `ck` reads the same file, also while the daemon doesn't run and before a waiting
  change is approved. For `ck`, a variable of its terminal comes first, then this
  setting, then the network settings of macOS or Windows. `ck setup` writes the
  setting when the file names none and its terminal has a proxy in a variable, or else
  when the network settings of macOS or Windows have a fixed HTTP proxy for HTTPS. It
  runs no script that chooses a proxy, and says so.

Approving a project folder or installing from the catalog through `ck` still
requires the computer's check at every level. So does `ck app trust`; device
pairing keeps its confirmation as well.

Unstamped, a valid `daemon.jsonc` applies on startup and edits apply on the
next file poll. Stamped, changes are active on the next request after approval,
without a restart, except `proxy`, which counts at each module's next start. A pending or invalid file leaves the last active values in
force, or the defaults when none are available. An invalid `daemon.jsonc`
blocks stamping rather than dropping the settings. On upgrade from a stamped
installation that has no approved `daemon` layer, the defaults apply and any
existing `daemon.jsonc` is treated as an edit awaiting approval.

### Choose or inspect a safety level

```sh
ck safety                     # show the match or the nearest level and differences
ck safety set careful         # review and apply the Careful preset
ck safety set locked --json   # report the outcome as one JSON object
```

A level fills in marked user settings once. The daemon does not store a
current level: `ck safety` reports the best match to the current values, or
Custom with the nearest level and what differs. It also reports whether the
store is stamped, any file errors, and settings that are approved but not yet
running in a module. `ck safety --json` reports the same read as JSON.

Applying a preset on an unstamped install does not ask for settings approval.
On a stamped install, the current `settings_changes` policy governs. From the
defaults, none of the presets fits in a one-field Verify it's you prompt: apply from
the desktop app or have a trusted phone available when you apply from `ck`.
If a touched file has unapproved edits, settle them before applying the level.
A stamped apply commits one generation; unstamped plans apply one file at a
time, so a later failure can leave earlier files changed. Run `ck safety` to
see where you ended up. A module whose settings file CortexKit doesn't accept is
left out: the other modules get the level, and the command names the file and the
setting and ends with exit code 0. When an agent runs it while settings approval is on, the
level waits for your card and the command says so. `ck safety set` exits nonzero if declined, if approval
is unavailable, or if it fails. Its JSON reports `safety_level` (or `null`),
`safety_level_changed` (`null` if a write could not be confirmed), and a
`safety_level_reason` on failure.

Interactive `ck setup` and bare `ck` offer a level if none matches and the
question has not been answered. Dismissing it without choosing leaves it open
for next time. Use `ck setup --safety-level <open|balanced|careful|locked>` to
choose explicitly, even after answering once. `--yes` chooses Balanced only
if the question is open. Neither flag approves a settings change or the
separate module-control check. Dry runs and uninstall do not offer or apply
a level and cannot be combined with `--safety-level`. If the level step is
declined, unavailable or fails, setup reports it without undoing a successful
installation or changing its exit status. Bare `ck` still opens the app.

### Safety level limits

- **Local processes and unstamped stores.** Any process running as the local
  owner can loosen those settings by editing `daemon.jsonc` on an unstamped
  store. The edit takes effect at the next poll without a check. A sealed store
  whose key cannot be loaded runs as unstamped, so `daemon.jsonc` governs until
  the key is restored. On a stamped store, `settings_changes: "no_prompt"`
  similarly lets a local owner process loosen the daemon settings without a
  check by applying an eligible edit plan.
- **Recovery.** If the daemon starts in `store_missing` or `store_unverified`,
  it enforces the defaults, not Locked's settings. A running daemon that
  enters recovery keeps its last active values or the defaults; it does not
  take authority from `daemon.jsonc`. Level reads and plans refuse with
  `config_gated`, so `ck safety` cannot show a level until recovery is complete.
- **Undo and minimum daemon version.** Undo to a release that predates these
  settings loses their effects. The first generation committed
  without a check under `no_prompt` records `no_check_by_setting` and sets a
  minimum daemon version in the store. Once set, `ck upgrade --undo` refuses
  an older or unidentifiable target even if undo approval is off, and reports
  “The settings on this computer need version X of the CortexKit service or a
  later one, so this update can't be undone”, with the required version in
  place of X. It checks
  before asking or stopping the stack and again after shutdown, before
  restoring anything. If it cannot read the store to check the minimum version,
  it refuses the undo. A manual reinstall with an older installer or package
  bypasses that minimum version. The older daemon cannot read a store with
  `no_check_by_setting`; reinstall a daemon that supports it to read the store.
- **History clients.** A `config.history` reader built with an older
  `subc-control` cannot decode history containing `no_check_by_setting`. Use an
  updated client, including an updated desktop app, to read that history.
- **Incompatible approved layers.** If an undo target's built-in schema
  rejects the approved `daemon` layer, the layer is invalid and the daemon
  uses the last active values or the defaults. An edit plan can replace that
  layer in full. Read the plan before approving: the plan data says the layer
  is discarded, but the desktop prompt itself does not. This replacement does
  not qualify for the one-field Verify it's you prompt or the tightening-only exception.
- **Setup and upgrade from a stopped stack.** At Locked, starting the old
  daemon early also starts its enabled modules. If it cannot be started early,
  the approval comes after installation steps, not before them.
- **Modules not running.** Preset reads and plans see only modules with a
  currently admitted settings declaration. A stopped, crashed or not yet
  connected module contributes no entries. Recheck the level after it connects.

### Stamp, plan and approve

Stamping snapshots the daemon configuration, the built-in `daemon` settings,
opted-in modules' declared layers and every module's covered program files.
Review the complete stamp on the desktop approval surface, then approve its digest:

```sh
ck config stamp
ck config apply <digest>
```

The terminal is not a trusted review surface: running `apply` requests approval;
it does not supply it. Release builds currently have no enabled surface that
can approve a stamp and return `approval_surface_unavailable`, remaining
unstamped. Development builds with `dev-desktop-approval` can exercise desktop
approval, still bound to the digest and Verify it's you on the computer.

While unstamped, an opted-in module that has sent `config.declare` is told of
edits to its declared user file within about 2 s through `config.changed`.
Its next `config.get` returns the current file bytes. Creating or deleting the
file also triggers a notification; touching it or rewriting the same bytes does not.
If the file had a mistake and `config.get` was refused, the module is told the
same way, within about 2 s, when the file can be read again.

An approved stamp switches authority from live files to the approved store.
After stamping, edits are proposals, not authority. The whole `subc.jsonc`
document is covered, including ungated modules' entries and top-level policy.
An ungated module still reads its own files unchecked; status lists that gap.

A new module build can declare settings that have not yet been approved. If its
declaration matches neither the approved active nor pending declaration,
`config.get` still supplies the daemon's last approved active view, unchanged;
new keys absent from that view use the module's schema defaults. Its optional
`declaration_pending` reply object is `{}` before a plan exists, or contains
`plan_digest` for a pending plan carrying the new declaration. The module must
not keep an editable file copy as its authority: only the daemon holds the
approved store. With no approved active view, it still receives `config_gated`
(`no_approved_config` availability), never permission to read unapproved files.

The module can ACK the active view's catch-up attempt without activating a new
generation. `ck config status` and settings report the declaration awaiting
approval and, after that ACK, the module running its last approved settings.
Approve a plan carrying the new declaration to deliver and activate the next
generation normally. While the approved store is in recovery or the daemon has detected tampering (see Integrity and platform limits below), modules are refused as before; the fallback never serves a view the daemon cannot vouch for.

While the config gate is on, script modules are refused with `program_refused`.
This includes executable `#!` scripts and modules launched through a known
interpreter such as Node, Bun, Deno, Python or sh, even when the script is listed
as a covered program file. The interpreter re-reads the script by path after the
gate checks it, leaving a window for the file to be swapped. Ship the module as
a compiled program instead. With the gate off (unstamped), scripts still start
as before. The `config.status` field `interpreter_only_covered` remains on the
wire for compatibility, but is always empty; interpreters are no longer admitted
with partial coverage.

For changes, use:

```sh
ck daemon lint
ck config plan
ck config apply <digest>
ck config status
```

Plans bind the reviewed inputs and base generation. If an input in the plan's
read set changes, approval fails with `plan_stale`; make a new plan and review
it again. Status and file previews record a pending proposal, but do not
approve it. A normal applying rescan, including checked apply, returns
`config_gated` before the legacy prompt policy asks you to verify it's you. A checked candidate preview
only compares client text and records no proposal.

Approval and activation are separate. After `config.apply` commits a change,
rollback or initial stamp, the supervisor reconciles module additions, removals,
enabled state, health,
drain budgets, restart policy and registration timeouts from the approved
generation. Launch changes are staged for the next spawn; approval does not
restart an already-running module just to change its launch settings. A runtime
stop or start override lasts until an approved generation changes that module's
entry. An unrelated approval does not undo it. Module-layer delivery retains its
own activation and failure state.

#### Program updates while stamped

A genuine CortexKit release needs no approval of its own. When a module's
program differs from the approved one at a start, the daemon admits it and
records it as an approved generation with the channel `release` if all of this
is true:

- Only the content of program files changed. A module always starts with its
  approved arguments, environment, folder and settings, so an unapproved edit of
  those stays unused and doesn't hold up the update. What the new version brings
  in settings is described below.
- Every changed file is in one of our signed release lists that `ck` keeps in
  `release-index`, under the program's own name, for this kind of computer and
  with the same SHA-256.
- The version isn't older than the highest one approved for the module. The one
  exception is the version that the last update replaced: it may come back once,
  so that `ck upgrade --undo` works. If a list gives a component no version, only
  the program that the newest list names passes.
- The newest list that this daemon ever read still allows the version. The
  approved store remembers how new that list was. With only an older list on
  disk, or none, no changed program is admitted.
  A list dated more than a day after the computer's clock can be used, but its
  date doesn't count, so that one list signed with a wrong clock can't make every
  later list look old. The log names such a list.

A release may bring values for settings that didn't exist before, and changes
none that did. The daemon records its settings as a second generation with the
channel `release`, before the module gets any values. New settings start with
their built-in value. A changed built-in value is only a suggestion. A value the
new version refuses gives way to the built-in one. Lines of settings files that
only the new version understands wait for an approval. `ck config show <module>`
and the history name each of them, and `ck config status` lists those to look
at. [What a new version may change in the settings](module-surface.md#what-a-new-version-may-change-in-the-settings)
has the whole rule.

Two files are the same program when their path, length, SHA-256 and, on macOS,
signature are the same. A copy with the same bytes needs nothing.

On macOS there is one path that may change. `ck` can put a module's program into
a small app of the module, so that macOS asks for permissions under a readable
name. `<data home>/cortexkit/bin/<program>`, the path in `subc.jsonc`, is then a
relative link to `../apps/<module id>/<Name>.app/Contents/MacOS/<program>`. A
program that moves from the first place to the second or back counts as staying at
the same path, if it is a release and everything above holds for it. This gives
nobody a new way in: whoever can write into `apps/` can write into `bin/`, and
only a file that CortexKit released passes in either place. Any other link needs
an approval, for example one to a file elsewhere, into another module's folder or
through another link, and so does a file that no list names. A development
placement record doesn't cover such a move either.

Any other program is refused. `supervisor.list` and `supervisor.health` carry
the reason in `stopped`, with a code and a sentence, and `ck health`, `ck module
list`, `ck module status`, `ck config status` and `ck doctor` show it. The
daemon reads the file again at every start, and when the file or the release
lists change. A module whose program is fine again starts by itself.

A daemon built with `dev-placement` also admits a build whose placement record
names the module and the file's SHA-256. It records a development generation,
which a released daemon ignores.

A release that starts this way gets the [first-party mark](#first-party-mark)
as it would on an unstamped install.

Listeners and other daemon-restart settings remain approved but inactive until
the next deliberate daemon start. The `config.apply` reply always includes
`restart_required`; true means that generation includes a daemon setting still
waiting for that start, or a change of `proxy`, which every module waits for. A
launch change merely waiting for `next_spawn` doesn't count.
Status lists known differences in `approved_but_inactive`, naming the module,
entry and activation boundary and separating approved and in-force fingerprints
without printing credential bytes. `supervisor.list` reports runtime `enabled`
separately from approved `configured_enabled`.

With `--config-store-root`, a daemon verifies the store before startup. If the
store is stamped, it starts from the newest approved generation's daemon
snapshot, including its module set and listeners. A changed or deleted live
`subc.jsonc` is only a pending proposal; it
cannot change startup authority. An unverifiable store follows the recovery
rules below rather than falling back to live files.

A module retired from supervision keeps its reserved id, so no other process can
register under it. Release it explicitly:

```sh
ck module release old-module
```

While stamped, release checks membership in the approved generation. A pending
file edit that re-adds an approved-removed module does not block release.

### First-party mark

`first_party: true` means the daemon verified the running image of a ready,
supervised module against the
[kept signed release index](data-model.md#kept-release-index), or against a
[placement record](data-model.md#development-placement-records) on a
development daemon. The spawn's own HELLO must say
`hosts_third_party_code: false`. This holds with and without a stamped store,
which `ck setup` and `ck upgrade` don't make. Scripts, script-runner registrations and
code-hosting binaries do not qualify; neither do `prefix` registrations.
Loader variables (`LD_PRELOAD`, `LD_LIBRARY_PATH`, `LD_AUDIT` or any `DYLD_*`)
in the child's environment disqualify the launch even if their values are empty.

For `release` spawns, and for `development` spawns on an unstamped store,
activation approves exactly the declarations requested in that spawn's HELLO.
The approved set and its digest are empty before activation and after lowering.
The mark does not approve the configuration.

**On a stamped store**, these rules differ:

- The program that starts must be the approved one, or a release that the daemon
  [admitted](#program-updates-while-stamped).
- All kept lists together decide, as for that admission, and not only the one
  that `current` names. A list older than the newest one this daemon ever read
  proves nothing.
- If the daemon delivers settings to the module, the spawn must also have
  acknowledged the module's active generation. A release doesn't change that
  generation, so a restart after an update waits for no new one.
- The store records the declarations of a release as a generation with the
  channel `release` when they differ from those of the release before it, so
  the history names them. They approve nothing for a program that isn't a
  release.
- A `development` origin and its hosting flag come from the placement evidence
  in the store, and a person approves its declarations.

Turning settings approval off doesn't restart modules. Turning it on restarts
only those that a start would give another process; see
[What happens to running modules](control-plane.md#what-happens-to-running-modules).
A running release
keeps its mark, or gets it, if the daemon proved it at its start and the rule
that now applies still accepts it. Otherwise the module gets it at its next
start. A development build loses the mark until its next start.

The daemon publishes the mark, then drains and closes the spawn's earlier
own-caller routes to providers in its approved declarations. It leaves other
routes and the spawn's authority epoch alone. Modules should expect the SDK to
reopen each affected route once shortly after the module becomes ready, so the
provider sees the new mark and its approved entry.

A module can start before the computer has any kept release index, for example
after an update from an old version such as 0.24.99. The daemon proves its running image
at the launch all the same. When the first index appears, the daemon compares it
once with the hash from that launch. On a match the module gets its mark without
a restart, with the same effects as above. If the image wasn't proven, or the
index doesn't match, the module stays unmarked until its next start. That also
holds for a module that is carried through an in-place upgrade of the daemon
before the first index appears. An index that is damaged or can't be read isn't
"no index": a module that starts beside one doesn't wait for a better one.

The daemon rechecks the proof every ten minutes, when the kept index's
`current` changes, and when settings approval is turned on or off. It lowers a
spawn whose proof no longer qualifies, for example because its release was
withdrawn. A lowered spawn shows
`origin: other` and `first_party: false`, and only that spawn's routes are
closed. Failure to establish the mark does not stop a launch.

`ck doctor` warns (`module.not_recognized`) about a running module of this
computer that says `hosts_third_party_code: false`, has passed a health check
and still shows `origin: other`. On most computers it names
`ck setup <module>`, which compares the program file with the installed release
and puts that release back. `ck upgrade` doesn't: it compares the recorded
release, so it skips a file that was swapped by hand while its release is
current. If `<data home>/cortexkit/run/dev-origin/` exists, the warning says
instead that the build has no matching placement record. The doctor says
nothing if the store is stamped, if a connection override is used, or, on a
computer without that folder, about a module that setup doesn't install.

**Launch and publication limits:**

- Launch arguments in `subc.jsonc` remain editable. The mark verifies the
  image, not the arguments, and is only as strong as the local same-user
  boundary. It does not guard against placing a DLL beside a module program on
  Windows or rewriting the same program file in place between hashing and exec.
- A launch without a retained capture of its program is never marked, even
  if it would otherwise qualify. A component without a SemVer version gets
  `origin: release` only while the newest index names exactly the program that
  runs.
- A publisher's revocation reaches the machine only with `ck setup` or
  `ck upgrade`. On an unstamped install, a program running as the same user can
  delete newer generations and restore an older signed generation as `current`,
  re-admitting a genuine older release. A stamped store remembers how new the
  newest index was. Separately, a later release manifest that lowers or omits
  `min_version` re-admits older releases. That is a publisher mistake in the
  signed pipeline, not a change a same-user program can make to the signed
  floor.
- Setup and upgrade recover a consistent `current` after a process crash.
  Windows does not guarantee pointer consistency after power loss.
- If the install journal undoes a swap of `current`, a spawn
  lowered against the undone generation stays lowered until restarted.
- Rolling back a development placement removes its `development` proof.
  The restored program can still qualify independently as a signed release.

### Fonso policy trust root

A Fonso is your long-lived AI partner.

The optional `agent_policy_root` section of `subc.jsonc` pins the public Ed25519
key used to verify Fonso policies. It contains `key_id` (the first eight bytes
of SHA-256 of the raw key, as lowercase hex) and `public_key_hex` (the raw
32-byte key, as lowercase hex). A missing or invalid section means no pin, not
an implicit trust root. Check `ck config status` for configuration problems.

- `ck policy-root show` prints the current key id, fingerprint and retired ids,
  or `no pin`.
- `ck policy-root set --vault-key <name>` reads the named public key from the
  vault and prepares a pin when no valid pin exists. It can replace a malformed
  or null section, but cannot replace a valid pin or bypass the ledger checks.
- `ck policy-root set --public-key <64 lowercase hex> --key-id <16 lowercase hex>`
  prepares the same pin plan on a computer that only needs to verify signatures.
  On the computer that holds the signing key, run `ck auth public-key --id <name>`
  or `ck auth policy-root show` and read the public key and key ID at the time
  you prepare the plan. Never copy either value from a message. The plan output
  says the public key came from the command line, not the local vault. The
  confirmation shows the fingerprint, not where the key came from.
- `ck policy-root recover --body <file>` submits the recovery statement prepared
  by the vault. Recovery retires the old key without its consent; use it only if
  that key is lost or leaked.

Check the fingerprints before running the printed `ck config apply <digest>`.
Stamped installs use the existing configuration review; unstamped installs
require Verify it's you on the computer for these commands. Pin moves do not require a
restart. On an unstamped development install, hand-editing the section and
rescanning is an operator override outside the pin-move guarantees.

The daemon keeps rotated and retired ids in its owner-only
`policy-root/ledger.json` under the absolute daemon data directory. Do not edit
or delete the ledger. If it is deleted, restore it from backup; removing the
section does not make a previously pinned install eligible for a fresh ledger.
Stamped approvals record the ledger digest and row count. A ledger must retain
that prefix to authorize a pin. Config rollback preserves the current pin.
Stamping or recovering the store retires a known prior pin if the approved
section replaces or removes it. A cold recovery has no trusted prior pin and
starts its checkpoint from the readable ledger, if available.

If a move is interrupted after the ledger append, the daemon refuses the old
pin; retry the same plan, or after a restart re-submit the original statement
and approve the new digest.

### Remove the stamp

`ck config unstamp` builds a plan; `ck config apply <digest>` needs the same
trusted desktop or phone review, not Verify it's you alone. Ordinary unstamp is
never a small change; recovery unstamp has the fixed Verify it's you exception below.
Missing or invalid `subc.jsonc` refuses the
plan. Successful unstamp cancels the pending proposal and reconciles files at
once as an applying rescan would, keeping the store and history. Opted-in
modules whose view changes receive `config.changed` and can fetch their file
layers without another edit or restart. Restart-required daemon settings still
wait until the next daemon start.

### Integrity and platform limits

- Linux, Windows and ad-hoc or unsigned macOS use `digest_only` stores. A
  change made while the daemon runs is detected at the next use, but edits,
  replay, corruption and deletion while it is stopped are not protected.
  Relocating the data home (`XDG_DATA_HOME` or `HOME`) can start a daemon with no
  store and therefore no stamp. The Windows store uses a machine-local path,
  not roaming `APPDATA`.
- A team-signed macOS daemon can seal its store using a keychain anchor.
  Deleting the keychain item and rewriting the store as `digest_only`, or
  deleting both, bypasses that anchor. Real keychain access control, signed
  upgrades, denial and deletion still need verification on a signed build.
- A daemon binary predating the gate ignores the store and reads files
  directly on every platform. Generation ids are not guaranteed to continue
  after loss or replay of the store or recreation of the keychain item.
- On Unix, an in-place covered-file write between hashing and exec that keeps
  device and inode can run unhashed bytes for that spawn. On macOS, observing
  the executable path rather than the running image leaves a swap-before-exec,
  swap-back-before-observation gap. A later spawn rechecks identity.
- On Linux, Verify it's you needs the per-user polkit action installed under
  `/usr/share/polkit-1/actions` (installation requires root). Without it status
  lists Verify it's you as a missing surface. A policy authorization that did not
  ask a person does not approve a config change.

In `store_missing` or `store_unverified`, supervised modules do not start.
Recovery uses default listener and authorization settings. The phone surface
is unavailable because its supervised relay cannot start; recover by an
approved re-stamp through the desktop app, or an OS-approved unstamp, which asks
to turn off Settings protection. Restore denied key access before
either exit can write a sealed store.

A full disk doesn't lead to recovery. While the approved store can't be written, whatever
would change it fails with `config_store_io` and the reason of the system, for
example "No space left on device", and nothing of it is approved. The approved
settings stay in force, modules keep running, and new sessions work. A module
whose start has to record something waits and shows as restarting. Free some
space and repeat the step; the daemon needs no restart. An approval that was
stored before the disk was full, but whose settings file couldn't be written,
is written into the file later without another question.

The same code says that the store or its keychain item couldn't be read for a
check, for example because the daemon had no free file handle or the keychain was
locked. That refuses only the one request, and the next one checks again. A
store that was read and isn't what the daemon wrote, or a keychain item that is gone or
doesn't match, still means recovery. A read that fails while the daemon starts
does so too, until its next start.

The keys and their limits are in [`daemon-config.md`](daemon-config.md).


## 5. Restart the daemon

The daemon runs under the service manager that `ck setup` registered:

```sh
# macOS
launchctl kickstart -k "gui/$(id -u)/cortexkit.subc"
# Linux
systemctl --user restart cortexkit-subc.service
# Windows
schtasks /End /TN "\CortexKit\subc-daemon"
schtasks /Run /TN "\CortexKit\subc-daemon"
```

On a Windows computer where another account set CortexKit up first, that task is
theirs. Yours is `\CortexKit\subc-daemon-<SID>`, with the SID that `whoami /user`
prints. `ck stack restart` always uses the right one.

A daemon restart closes every route, re-reads the configuration, writes a new
connection key, and ends any module process the previous daemon left behind
before it starts new ones. Clients reconnect by re-reading the connection file.

New macOS LaunchAgents restart after a failed exit or fatal signal, but not a
clean exit (including the daemon's SIGTERM shutdown), with a 10-second launch
throttle. New Windows task definitions retry failures once a minute, up to 255
times, without a runtime limit or battery restrictions. They do not wake a
sleeping computer or add a resume trigger. Linux keeps `Restart=on-failure`.

With `ck` 0.20.108 or later, existing installs get these settings too. Run
`ck setup --dry-run` to inspect the service-definition update. Interactive
`ck setup` shows the same step before `Continue? [y/N]`; `--yes` accepts the
plan without asking (non-terminal callers also proceed without a question).
On macOS the step explicitly reloads the LaunchAgent with bootout/bootstrap:
**the daemon and every module restart**, so choose a time for that interruption.
An ordinary registration/start still refuses an unplanned live LaunchAgent
replacement. On Windows, setup updates the registered task with
`Set-ScheduledTask`, without stopping its current instance. New settings govern
future instances. Linux reloads changed systemd units without stopping the
running daemon; its existing `Restart=on-failure` policy is unchanged.

When `ck upgrade` activates a daemon upgrade, it regenerates an outdated owned
definition inside that same restart (between stop and start on macOS/Windows,
before systemd's reload/restart on Linux), not with a second restart. An upgrade
with no daemon activation does not restart it just to refresh a definition;
use setup for that case.

Only setup-owned definitions are reconciled. Missing inventory ownership,
unrecognized legacy contents, or semantic user edits produce a refusal, not an
overwrite. Formatting alone does not trigger an update: plist keys and typed
values, task XML elements/attributes, and systemd section/directive values are
compared after parsing. Windows also reads the registered task rather than
trusting the XML file alone. See the [setup contract](setup-and-upgrade-contract.md#service-definition-reconciliation)
for the legacy ownership and comparison rules. Back up and resolve a refused
definition deliberately; deleting inventory entries does not authorize adoption.

## 6. Who is connected

```sh
ck routes             # live consumers of every module
ck routes aft         # live consumers of one module
ck provenance aft     # what the daemon observed about the process beside what the module declared
```

## 7. Activity

```sh
ck activity                         # newest 100 events
ck activity --module aft --since-ms 1767225600000
ck activity --kind subc.module_restarted -f
```

Filters are exact matches and combine: `--agent`, `--project`, `--module`,
`--kind`, `--since-ms`, `--until-ms`, `--limit`. Times are shown in UTC. See
[`activity-ledger.md`](activity-ledger.md) for what is recorded.

## 8. This machine's id

```sh
ck machine show
ck machine adopt <32-hex-id>    # restore a previous id; applies at next daemon start
```

`adopt` refuses while the daemon is running unless you pass `--force`, and even
then the running daemon keeps serving its current id until it restarts.
