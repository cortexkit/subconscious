# Durable state

The daemon is a router and supervisor; it keeps no database of its own. What
it does keep across restarts is a small set of files, listed here with their
paths, formats, writers and what happens when one is absent or damaged. Paths
use these roots:

- `<data home>`, as the daemon resolves it: `$XDG_DATA_HOME`; else, on
  Windows, `%LOCALAPPDATA%` (or `%USERPROFILE%\AppData\Local`); else
  `$HOME/.local/share`, then relative `.local/share` (`default_data_home` in
  `crates/subc-daemon/src/daemon_config.rs`; test
  `default_data_home_matches_golden_fixture` (`crates/subc-daemon/src/daemon_config.rs`)).
- `<install home>`, as `ck setup` resolves it for binaries and its inventory:
  `%LOCALAPPDATA%\cortexkit` on Windows; otherwise `<data home>/cortexkit`
  with `$XDG_DATA_HOME` or `$HOME/.local/share` (`data_directory` in
  `crates/subc-core/src/setup/apply.rs`).
- `<config home>`: `$XDG_CONFIG_HOME`; else, on Windows, `%APPDATA%` (or
  `%USERPROFILE%\AppData\Roaming`); else `$HOME/.config`
  (`default_config_home` in `crates/subc-daemon/src/daemon_config.rs`).

Empty values count as unset. Windows data stays local so large module databases
do not sync with a roaming profile; configuration can still roam. A relative
data home is refused instead of being resolved against the working directory
(`daemon_run_dir` in `crates/subc-daemon/src/daemon_config.rs`).

## 1. Overview

| Path | What | Writer | Survives daemon restart |
| --- | --- | --- | --- |
| `<config home>/cortexkit/subc.jsonc` | Daemon and module configuration. | The operator and `ck setup`. | Yes. |
| `<data home>/cortexkit/run/` | The run directory, created `0700`. | The daemon. | Yes. |
| `$XDG_RUNTIME_DIR/subc-connection.json`, or `<data home>/cortexkit/run/subc-connection.json` on Unix when `XDG_RUNTIME_DIR` is unset or empty; `<temp dir>/subc-<user>.connection.json` if neither location is available | Endpoint, key and daemon identity (section 2). | The daemon at start. | Replaced at each start. |
| `<profile>\AppData\Local\cortexkit\run\subc-connection.json` (Windows, temporary-directory fallback only) | The same information, at a location found without the environment (section 2). | The daemon at start; optional. | Published when possible at each such start. A stale file is removed or replaced; one that passes the liveness checks for another daemon is kept. |
| `run/daemon.lock` | Ownership of the run directory (section 3). | The daemon. | The file stays; the lock dies with the process. |
| `run/live-children.json` | Supervised processes, for the orphan sweep (section 3). | The daemon. | Yes, read once at the next start. |
| `<data home>/cortexkit/run/dev-origin/<module>.json` | Development placement evidence (section 3). | `place-module.sh --place`. | Yes, removed on placement rollback. |
| `run/terminals.jsonl` | Module exit history (section 4). | The daemon. | Yes. |
| `run/activity.jsonl` | The activity ledger (section 5). | The daemon. | Yes. |
| `run/logs/subc.<YYYY-MM-DD>.log` | The daemon's own log, one segment per UTC day. | The daemon. | Yes, pruned by age. |
| `run/logs/<module>.stderr.log` | Captured stray stderr and stdout of each module. | The daemon. | Yes, rotated by size. |
| `<data home>/cortexkit/machine-id` | This machine's id (section 6). | The daemon, once; `ck machine adopt`. | Yes. |
| `<data home>/cortexkit/<module>/store.db` | A module's store, when central storage is configured. | The module. | Yes. The daemon only names the path. |
| `<install home>/apps/<module id>/<Name>.app` (macOS) | The app of a module's program or of one of its two helpers with an app; `bin/<program>` links to the program in it. See the [setup contract](setup-and-upgrade-contract.md). | `ck setup`, `ck upgrade`. | Yes. |
| `<install home>/installer-manifest.json` | What setup installed (section 7). | The installer, `ck setup`, `ck upgrade`. | Yes. |
| `<install home>/setup/first-app/` | The app download that a first install keeps until the person opens the app; see the [setup contract](setup-and-upgrade-contract.md). | `ck setup`, `ck app open --after-setup`. | Yes. |
| `<install home>/setup/app-next/` | A downloaded and verified new version of the app that waits until the app is closed; see the [setup contract](setup-and-upgrade-contract.md). | `ck upgrade`; every `ck` that places it. | Yes. |
| `<install home>/setup/app-placement.json` | The last result of keeping or placing such a version. The daemon shows it in `updates.status`. | The same commands. | Yes. |
| `<install home>/release-index/` | Signed release index generations shared by modules and desktop app verification (section 7). | `ck setup`, `ck upgrade`; the first list also the service's check for updates. | Yes. |

Module logs (`<module data dir>/logs/<module>.<YYYY-MM-DD>.log`) are written by
each module, not by the daemon; see [`logging.md`](logging.md).

## 2. Connection file

The connection file holds the loopback endpoints, a 32-byte random key, the
daemon id, its pid and its version (`ConnectionInfo` in
`crates/subc-transport/src/connection_file.rs`). The daemon writes it to
`$XDG_RUNTIME_DIR/subc-connection.json` when `XDG_RUNTIME_DIR` is non-empty.
On Unix, when `XDG_RUNTIME_DIR` is unset or empty (as under the launch agent
`ck setup` installs on macOS), the daemon writes `subc-connection.json` to
its run directory because the system temporary directory is cleaned of old
files. The path resolver falls back to `<temp dir>/subc-<user>.connection.json`
if neither directory is available (`connection_file_path` in
`crates/subc-daemon/src/bootstrap.rs`). The shipped daemon still refuses to start
if it cannot resolve its run directory. On Unix `<user>` is the numeric uid. On
Windows it is the first non-empty value of `USER`, `USERNAME`, `HOME` and
`USERPROFILE`, with every character other than an ASCII letter, digit, `-` or
`_` replaced by `_`, or `unknown` when none is set. The daemon writes through
a temporary file and a rename, mode `0600` on Unix and a private discretionary access control list (DACL) on Windows.

On Windows, when the file falls back to the temporary directory, the daemon
also publishes the same information at
`<profile>\AppData\Local\cortexkit\run\subc-connection.json`, where
`<profile>` is the profile folder Windows records for the account
(`subc_os::profile_dir`), so a client that must not read the environment can
construct its location. This second file is optional: once the first file is
written, a failure to write it only logs a warning. Here "live" means passing
two authenticated loopback checks 1.5 s apart. The daemon keeps an existing
file there that passes them for another daemon, and removes or replaces a
stale one.

- Readers refuse a file that is not owned by them, is readable by group or
  others, does not parse, or has an unsupported schema, no endpoints or a short
  key. Tests:
  `owner_only_file_validation_refuses_a_different_effective_uid` (`crates/subc-transport/src/connection_file.rs`),
  `read_rejects_group_or_world_readable_file` (`crates/subc-transport/src/connection_file.rs`),
  `validate_rejects_unsupported_schema_empty_endpoints_and_short_key` (`crates/subc-transport/src/connection_file.rs`).
- The writer refuses to publish beneath a directory another user can write.
  Test: `a_group_writable_ancestor_refuses_and_the_same_tree_without_the_bit_publishes` (`crates/subc-transport/src/connection_file.rs`).
- General transport discovery finds the file this way (`discovery_candidates` in
  `crates/subc-transport/src/connection_file.rs`): an explicit `--subc` path is
  the only candidate; otherwise `SUBC_CONNECTION_FILE`, when set and non-empty, is the only
  candidate; otherwise it tries `$XDG_RUNTIME_DIR/subc-connection.json`, on
  macOS and Linux `<data home>/cortexkit/run/subc-connection.json`,
  `$HOME/.local/share/cortexkit/run/subc-connection.json` and the
  temporary-directory name above, in that order. Where `XDG_DATA_HOME` isn't
  set, `<data home>` is the one that the definition of the installed service
  names (`ServiceHomes` in `crates/subc-transport/src/service_homes.rs`). On Linux, when
  `XDG_RUNTIME_DIR` isn't set (after `su` or `sudo -u`) and `HOME` is the
  account's own home folder, it last tries `/run/user/<uid>`. It never searches the Windows
  profile file, so a run isolated through these variables can't reach the
  account's real daemon through it. Tests:
  `set_and_wrong_environment_path_fails_without_fallback` (`crates/subc-transport/src/connection_file.rs`),
  `discovery_follows_the_service_to_another_data_home` (`crates/subc-transport/src/connection_file.rs`) and
  `discovery_without_overrides_keeps_three_rung_order_and_deduplicates` (`crates/subc-transport/src/connection_file.rs`).
- `ck` chooses among the default files (`discover_reachable` in
  `crates/subc-transport/src/connection_file.rs`): a readable file whose
  endpoint refuses connections, with another readable file after it, is left
  by a daemon that is gone, so `ck` skips it with a warning naming it. A
  daemon that answers but fails the identity check stops the command with an
  error naming the other files; `ck` never tries a different daemon after
  that. A named file (`--subc` or `SUBC_CONNECTION_FILE`) is never skipped.
  Tests: `implicit_discovery_skips_a_default_file_nothing_listens_at` (`crates/subc-transport/src/connection_file.rs`),
  `implicit_discovery_keeps_a_listening_file_and_names_the_rest` (`crates/subc-transport/src/connection_file.rs`) and
  `named_files_stay_exclusive_under_reachable_discovery` (`crates/subc-transport/src/connection_file.rs`).
- A new daemon writes a new key. A client holding the old one fails the
  handshake and must re-read the file. Test:
  `key_rotation_rejects_old_connection_file_then_accepts_reread_file` (`crates/subc-transport/tests/handshake.rs`).

## 3. Run-directory lock and the live-children record

Before touching the run directory, the daemon takes an exclusive advisory lock
on `daemon.lock` and holds it until it exits. A second daemon over the same
data home refuses to start and leaves the first daemon's modules alone. The
kernel releases the lock however the process dies, so a crashed daemon never
blocks the next one (`crates/subc-daemon/src/run_dir_lock.rs`).

`live-children.json` lists every supervised child (versioned JSON, rewritten
whole through a temporary file on each spawn and exit). At start, before
spawning anything, the daemon reads the previous record and ends each listed
process that is still the process recorded: same pid, same kernel start time
and same executable image. A process that fails any check is never signalled.
On Linux a row can also name the module's cgroup folder, which contains the
name of the systemd unit. If the service now runs in a unit with another name,
it only looks whether that folder still exists. A missing folder and a gone
process mean nothing is left, so the row is dropped. A folder that still exists
is never written to, signalled or removed, and keeps its module blocked, as
does any path the service cannot check. `ck module status` then names the
folder and the record, and says what to do
(`crates/subc-daemon/src/cgroup_recovery.rs`).
A record with an unknown version is not swept. On Windows the job object is the
primary cleanup and the sweep is a fallback (`crates/subc-daemon/src/live_children.rs`).

A planned stop ends only after the last write of the record: the temporary
file, the rename and the directory sync
([limits](concurrency-and-time-limits.md#13-modules)). A daemon that ended
earlier can leave a `.live-children.json.<pid>.<n>.tmp` file; the next start
removes it once it holds the lock.

Tests:
`a_second_daemon_over_the_same_data_home_refuses_and_leaves_the_owners_modules_alone` (`crates/subc-core/tests/run_dir_ownership.rs`),
`a_killed_daemons_lock_does_not_block_the_next_daemon_and_its_orphan_is_swept` (`crates/subc-core/tests/run_dir_ownership.rs`);
`a_planned_stop_leaves_an_empty_record_and_no_temporary_file` (`crates/subc-core/tests/daemon_shutdown.rs`);
and `orphan_of_a_killed_daemon_is_ended_by_the_next_daemon_before_it_respawns` (`crates/subc-core/tests/daemon_shutdown.rs`).

### Development placement records

`place-module.sh --place` atomically writes
`<data home>/cortexkit/run/dev-origin/<module>.json` with mode `0600` after a
verified placement and before it starts or restarts the module. The record
holds `schema` (currently `1`), `module_id`, `program_sha256` and
`published_commit`. Only daemons built with `dev-placement` read it for this
proof. A missing, malformed or mismatched record gives no development proof.
Placement rollback deletes the record before restart; any release proof for
the restored program is checked separately.

For `cerebellum`, a successful standalone placement can additionally write the
owner-only (`0600`) `cerebellum.companions.json` beside `cerebellum.json`. Its
closed JSON schema is:

- `schema`: `1`.
- `program_sha256` and `published_commit`: the main record's 64- and 40-digit
  lowercase hexadecimal values, respectively.
- `companions`: an object containing exactly `ck-cerebellum-pim` and
  `ck-cerebellum-fda`, each with a 64-digit lowercase hexadecimal SHA-256 digest.

The selected, verified staging sidecar (`.sha256.postsign` takes precedence
over `.sha256`) must list the main artifact and both helpers under their exact
basenames. Both installed helper digests must match those rows. Finding a
helper in the install directory is not evidence that the card listed it.
Placement clears the previous companion record before replacing the main
binary and publishes a new one atomically only after the standalone placement
succeeds. Rollbacks, recorded fleet updates, and placements without a matching
pair leave no companion record. A missing, malformed, or mismatched companion
record gives no development proof for helpers.

A module owner who deploys with their own script writes the record with
`scripts/fleet/write-dev-origin-record.sh <module> --repo <checkout> --staged <program> --write`.
It reads the commit from the program's own `--manifest` (or, for a program
without one, its `--version`), refuses a commit that is on no branch of origin,
and binds the record to that file's sha256. Call it after swapping the new
program into the spawn path, or just before the restart, so the next spawn is
marked. Never call it for bytes that will not be the ones started. Without
`--staged`, the script writes the record for the module's running image, which
takes effect only when those same bytes are next spawned. This writer has no
verified sidecar: `--write` clears any previous companion record before it
replaces the main record, and never writes a new companion record.

## 4. Terminal journal

`terminals.jsonl` appends one JSON line per module exit: the module id, the
daemon incarnation, and the exit record (time, exit code or signal,
disposition). A `daemon_shutdown` line marks where a daemon began an announced
shutdown. Retention: 1 MiB per file, three rotated files, 30 days
(`crates/subc-daemon/src/terminal_journal.rs`).

The journal is best-effort. If it cannot be opened or written the daemon keeps an
in-memory ring and continues. A torn final line is skipped on read. The next append
opens the file again, at most every five seconds while that fails, and ends the
torn line first. `journal_write_failures` includes
records dropped when the writer queue fills or filesystem writes stall.
`supervisor.terminals` and
`ck module terminals` merge the journal with the in-memory ring, so exits from
before a daemon restart remain visible. Tests:
`daemon_restart_recovers_terminal_when_the_ring_is_empty` (`crates/subc-core/tests/durable_terminals.rs`),
`daemon_boots_with_missing_terminal_journal` (`crates/subc-core/tests/durable_terminals.rs`),
`daemon_boots_with_empty_terminal_journal` (`crates/subc-core/tests/durable_terminals.rs`).

## 5. Activity ledger

`activity.jsonl` records consequential events from the daemon and from modules,
each with a sequence number that continues across restarts and the daemon
incarnation that wrote it. Retention defaults to 30 days and 64 MiB in total
(`activity.max_age_days`, `activity.max_total_mb`). The ledger has its own
writer thread and a bounded queue; it never blocks routing, supervision or
shutdown. The full contract is in [`activity-ledger.md`](activity-ledger.md).

## 6. Machine id

`<data home>/cortexkit/machine-id` is one line of 32 lowercase hexadecimal
characters. The daemon reads it before accepting connections and mints it only
when the file is absent. A file that does not parse stops the daemon by name
and is left untouched; the daemon never replaces a present file. Only
`ck machine adopt <id>` replaces it, and the change takes effect at the next
daemon start (`crates/subc-daemon/src/machine_id.rs`).

The id is a name for the machine, never an authority: nothing may grant trust
because two messages carry the same id. Tests:
`a_second_boot_with_the_same_data_home_serves_the_same_machine_id` (`crates/subc-core/tests/machine_id.rs`),
`a_corrupt_machine_id_file_stops_boot_by_name_and_is_left_untouched` (`crates/subc-core/tests/machine_id.rs`),
`ck_machine_adopt_refuses_a_running_daemon_and_force_never_changes_what_it_serves` (`crates/subc-core/tests/machine_id.rs`).

## 7. Installer inventory

`installer-manifest.json` records the ownership of installed binaries, PATH
edits and service registrations at commit. `installer.journal` records the
steps of an interrupted installation, upgrade or uninstall for recovery under
the install lock. `ck setup --uninstall` removes only what the inventory names,
and leaves configuration and module stores in place
(`crates/subc-core/src/setup/inventory.rs`, `crates/subc-core/src/setup/uninstall.rs`;
test `uninstall_removes_only_inventory_paths_and_retains_configuration_and_stores` (`crates/subc-core/src/setup/uninstall.rs`)).

### Kept release index

`<install home>/release-index/` holds `gen-*` directories, each with a signed
pair (`index.json` and `index.json.sig`). `current` names one generation: it
is a relative symlink on macOS and Linux, and a regular file containing the
generation name on Windows. The Windows reader also accepts a legacy symlink.
On Unix the directories are `0700` and the files `0600`; on Windows the
directories have an owner-only ACL that the files inherit.

The service's check for updates keeps the first list of an installation that has
none ([conditions](setup-and-upgrade-contract.md#update-checks-that-the-service-runs)).
After that, only setup and upgrade change what is here.

Setup and upgrade prune only after the install journal step has retired. They
keep the generation named by `current`, the newest five verified generations
(by signed `generated_at_ms`, with ties broken by name in ascending order),
and every older verified generation with an asset whose `executable_sha256`
matches the `sha256` of a currently installed managed binary in
`installer-manifest.json`. The rule covers desktop and module binaries alike;
no generation field is added to the inventory. A transient generation read
failure or any inventory read failure defers pruning to a later run.

## 8. What is not durable

- Routes, scopes and their epochs. A daemon restart closes every route, and
  scope owners re-register with `scope.sync`. Until an owner does, a scoped
  `route.open` is refused with the retryable `scope_not_synced`.
- Health reports, stderr tails and spawn events. They start empty in each
  daemon incarnation.
- The catalog. Modules re-register with `HELLO` after a restart. The
  [first-party mark](operating-the-daemon.md#first-party-mark)
  identifies a ready supervised spawn of a verified release or (on a
  development daemon) a verified placement. The spawn's own HELLO must say it
  does not host third-party code. The mark belongs to that spawn, not to the
  kept evidence. A lowered spawn shows `origin: other`.
