# What a module sees

A module is a separate process that the daemon supervises and routes to. This
document describes the module's side of that relationship: how it is started,
how it registers, what it receives when a client opens a route to it, how its
health is checked, and how it is stopped and replaced. The frame format is in
[`wire-contract.md`](wire-contract.md) and the channel-0 operations are in
[`control-plane.md`](control-plane.md).

Most modules use an SDK, which implements everything below:
`crates/subc-client-rs` for Rust and `clients/subc-client`
(`@cortexkit/subc-client`) for TypeScript. A module that implements the wire
itself must carry the behaviours listed in
[`client-affordances.md`](client-affordances.md).

## 1. Configuration

A module is supervised when it has an entry under `modules` in
`<config home>/cortexkit/subc.jsonc` (`crates/subc-daemon/src/daemon_config.rs`):

```jsonc
{
  "version": 1,
  "modules": {
    "example": {
      "program": "/path/to/ck-example",
      "args": [],
      "env": { "EXAMPLE_MODE": "fast" },
      "enabled": true,
      "reserved": false,
      "protocol": "subc",          // or "none"
      "registration_channel": false,
      "overlap": "exclusive",      // or "safe"
      "drain_timeout_ms": 30000,
      "route_bind_relay_timeout_ms": 12000,
      "restart": { "max_restarts": 3, "window_secs": 600, "backoff_ms": 100, "max_backoff_ms": 30000 },
      "health": { "cadence_ms": 30000, "deadline_ms": 5000, "failure_threshold": 3,
                  "on_degraded": "report", "on_failing": "report", "critical": false }
    }
  }
}
```

The values shown are the defaults; every key except `program` is optional.
Leave `drain_timeout_ms` out unless you want to change it: a module that
declares `accepting-drain/v1` gets 10 minutes for a restart only while the key
isn't set (section "Module lifecycle").
The meaning of each timeout, and the keys that may also appear at the daemon
root, are in [`daemon-config.md`](daemon-config.md).

- `reserved: true` means only the process the daemon spawned may register this
  module id (section 3). Use it for modules that hold authority, such as a
  credential vault. `reserved_prefixes` extends the protection to every id
  under a prefix. `reserved: true` together with `protocol: "none"` is refused
  when the configuration is read, because such a module never registers. Test:
  `reserved_true_with_protocol_none_is_refused_with_the_reason` (`crates/subc-daemon/src/daemon_config.rs`).
- `protocol: "none"` declares a program that speaks no subc wire. The daemon
  supervises its process and nothing else: it passes no `--subc` argument and
  no launch nonce (it still sets `SUBC_MODULE_ID`), never sends it
  `health.check`, and refuses every `route.open` to it with
  `module_no_protocol`. Its health can instead be probed over plain HTTP by
  setting `health.http` to a loopback `http://` URL; that key is refused on a
  `protocol: "subc"` module (test
  `http_health_refuses_non_loopback_https_and_wire_modules` (`crates/subc-daemon/src/daemon_config.rs`)).
  A clean exit the daemon did not ask for counts as a crash. Tests: `route_open_to_a_protocol_none_module_is_refused_as_terminal_and_counted` (`crates/subc-core/tests/forwarding.rs`)
  and `a_protocol_none_module_is_never_probed_while_its_subc_twin_is_restarted` (`crates/subc-core/tests/forwarding.rs`);
  `protocol_none_unrequested_clean_exit_restarts_as_a_crash` (`crates/subc-daemon/src/supervise/terminal_history_tests.rs`).
- `overlap: "safe"` permits a blue/green swap (section 7). The default,
  `exclusive`, refuses it, because most modules are single writers to their
  store.
- `registration_channel: true` declares channel support to the
  [module settings gate](control-plane.md#module-settings). The daemon passes
  the channel to every `protocol: "subc"` child regardless of this key;
  without an approved configuration stamp, children that don't use the channel
  can register with their launch nonce. The gate refuses to approve a stamp
  if an enabled subc module entry lacks the declaration. Once the stamp is
  approved, the gate also requires the declaration for module admission.
  `ck setup` includes the key when it writes a managed subc module entry.
  `ck upgrade` adds it to existing managed subc entries that lack it. Neither
  command changes an existing value.

### Fleet-wide settings

A module can let a setting take one value across the person's computers by
marking it `"x-ck-fleet": true` in its settings schema (a named setting, never a
credential). Its `config.get` view may then carry a `fleet` layer before the
user layer: a snapshot with `layer: "fleet"`, no `path`, and the fleet document
as `bytes`. Read `effective` as usual; this computer's own user settings still
win. Only modules whose declared schema contains the mark receive the layer.
The reserved key registry module (`callosum`) delivers the signed records with
`config.fleet_deliver`
([control-plane.md](control-plane.md#52-configfleet_deliver)); no other module
may send it.

### A project's file that doesn't fit completely

A project's settings file can have settings that this version of your module
doesn't know or accept, because somebody in the team uses a newer one. The
service leaves those pieces out and uses the rest. The user and workspace files
only leave out settings this version doesn't know or that were approved while
unknown; they still refuse other mistakes. The
[rules](control-plane.md#module-settings) are in the control plane's reference.
`effective` is then the merged result without them, and the view has:

- `left_out`: one row for each piece, `{path, layer, code, warning?, message, value?}`.
  `path` is a JSON pointer into the file, `code` is `unknown`, `invalid`,
  `not_allowed` or `waiting`, and `message` is a finished sentence. With
  `warning: true` the piece holds a limit that doesn't count here. A reader that
  doesn't know a code shows the sentence. `value` is there for an `unknown` line of
  the person's own file, up to 4 KiB: a module that renamed a setting can go on with
  what the old name says. Nobody has checked it, so never write it to a log or show
  it. People and other programs never get it. Services before 0.25.70 don't send it.
- `more_left_out`: how many more pieces there are than rows.

When one of the two is present, an affected layer in `layers` isn't the file on
disk: its `bytes` are the rest of the file, written as JSON, and its `digest`
belongs to those bytes. So a module that builds its settings from `layers` sees
the same settings as one that reads `effective`. Never compare that digest with
the file. In `config.review` an affected layer is the rest of the file, too.

### What a new version may change in the settings

On a computer with settings approval on, a genuine CortexKit release starts
without an approval of its own. When its settings schema differs from the
approved one, the service compares the two at `config.declare`, before the
module gets any values. The module then gets one complete set of values with
its first `config.get`, so nothing restarts it a second time. The settings file
is never changed.

These changes of your schema reach a person at once:

| Change | What the module gets |
| --- | --- |
| A new setting | Its `default`. |
| A removed setting | Nothing for it. A line that is still in a settings file is left out. |
| A narrower schema that refuses the value from before | The new `default`. If the setting is required and has none, the optional group around it is left out, so the feature is off. |
| A setting that could be without a value (`"x-ck-required": false`) and now can't | Its `default`, if it had no value. |

These don't:

| Change | What the module gets |
| --- | --- |
| Another `default` for a setting nobody set | The value from before. Settings shows yours as a suggestion. |
| A `default` for a setting that may still be without a value | Still no value. Your code has to work without one. |
| A setting that a file already has a line for, or that a workspace or project may now set | Your `default`. The line waits for an approval. In a project's file it has to be changed for that. |

So never rely on a new `default` to change what a module does on computers that
have it already. If your new version can't work with the value from before, make
the schema refuse that value, or read a new setting instead. `sources` in the
view says `default` for a value from before, as for your own built-in value.

Two kinds of changes make all new settings of the version wait for an approval,
and the module runs with the settings approved last until then
(`declaration_pending` in the `config.get` reply):

- a setting with `x-ck-bound` whose value from before is refused, unless the
  new value is stricter;
- a new root-level setting that is required and has no `default`.

The settings of Connected Devices wait for Alfonso on this computer unless the
new setting starts with the strictest value its `x-ck-bound` allows. The same
goes for the first settings a module ever declares when its settings file is
already there, because an earlier version may have used that file.

Only the first start after the update counts. If the same program declares
another schema later, that schema waits for an approval. An undo of the update
brings back the schema and the values from before.

Without settings approval none of this applies: the module gets its files merged
over the defaults of the schema it declares.

## 2. Start-up

The daemon starts a `protocol: "subc"` module as
`<program> <args> --subc <connection-file>` with this environment
(`apply_wire_spawn_args_for_role` and `apply_child_env` in
`crates/subc-daemon/src/supervise/spawn.rs`):

| Variable | Value |
| --- | --- |
| `SUBC_MODULE_ID` | The configured module id. Register under exactly this id. |
| `SUBC_REGISTRATION_FD` | macOS and Linux: inherited descriptor for the module registration channel. |
| `SUBC_REGISTRATION_PIPE` | Windows: the name of the module registration pipe. |
| `SUBC_LAUNCH_NONCE_FD` | macOS and Linux: `3:<inode>`. Descriptor 3 is a pipe holding the one-time launch nonce. |
| `SUBC_LAUNCH_NONCE_PIPE` | Windows: the name of a one-time named pipe that serves the nonce to this process only. |
| `SUBC_LAUNCH_NONCE` | Windows only, while modules move to the named pipe: the nonce itself. Never set on macOS or Linux. |
| `SUBC_SPAWN_ROLE` | `swap_candidate` when the process is the replacement in a swap; absent otherwise. It selects a longer warm-up budget and grants nothing. |
| `CK_LOG`, `CK_LOG_MAX_AGE_DAYS`, `CK_LOG_ALARM_SEGMENT_MB` | Log filter and retention from the module's `log` block, when one is configured. |
| Entries from `env` | As configured. |

A fresh nonce is minted for every spawn. A module reads it once with
`subc_os::launch_nonce()` (Rust) or its SDK, which reads and closes the
descriptor and caches the value. See [`launch-nonce.md`](launch-nonce.md).

On an unstamped install, reload settings at startup as usual. The daemon drains
and restarts the module for a user settings edit whose strongest
[`x-ck-apply` policy](control-plane.md#module-settings) is `module_restart`, so
the running process does not need to refuse those new values at runtime.

For modules using the [settings gate](control-plane.md#module-settings), a
successful `config.declare` is a receipt, not approval of the declaration or
of saved settings. Its optional `view_problems` array identifies settings views
the new schema cannot use. Each problem has `scope` (`user` or `project`),
`project_id` for a project, and the refusal `code`. When known, `pointer` names
the key as a JSON pointer, `rule` names the failed validation rule, and `file`
names the settings file to edit. When `pointer` and `rule` don't say what to
fix on their own (for example, keys written twice in one settings file), the
optional `detail` member holds a short explanation to show as text, such as
which key paths stand twice, the line of each second occurrence and what to
keep. `ck doctor` shows `detail` instead of its generic text when it is
present. No setting values or raw bytes are included.

The daemon checks the user view, then project views in project-id order, using
live files on an unstamped install and immutable approved layers on a stamped
one. At most 16 problems are returned. `more_view_problems` counts confirmed
problems beyond that limit. `project_scan_incomplete: true` means not all
project views could be checked, for example because the project work queue was
full, a root was busy, or the project scan reached its time budget. It is also
true while a module that provides projects is enabled but doesn't answer. The
daemon knows such a module by the control operation `projects.enumerate` in its
last declaration. If no enabled module offers it, there are no projects and the
scan is complete. An enabled module that has never declared itself leaves the
scan incomplete, because it could be the one. These members are omitted when not
needed.
An old daemon can return just `{"op":"config.declare"}`.

Rust modules can read the diagnostics through
`ModuleHandle::config_declaration_problems()`; TypeScript providers use
`config.getDeclarationProblems()`. `config.get` still governs delivery. Do not
wait forever on a refused `config.get`: retain the last approved settings if
available and report the problem in health. If no approved settings are
available, report the refusal and remain unavailable for work that needs them.
Never treat a refusal as permission to fall back to unapproved files.
On a project-scoped `config.get`, `config_busy` means the request was not run.
You can retry with a new correlation ID and backoff.

## 3. Registration: `HELLO` and `HELLO_ACK`

After the transport handshake, the module sends `HELLO` on channel 0 with a
`ModuleHelloBody`: its manifest, `protocol_ver` (must be `2`), the optional
module-control ops it serves (`control_ops`, for example `["health.check"]`),
and its `launch_nonce`.

The daemon refuses the `HELLO` with an `ERROR` when
(`handle_hello` in `crates/subc-daemon/src/control/module_operations.rs`):

| Code | Cause |
| --- | --- |
| `invalid_hello` | The body does not parse, the connection is already registered, or the connection has already opened client routes (a connection is either a client or a module, never both). |
| `invalid_manifest` | `protocol_ver` differs between body and manifest, the id is empty, provenance, self-signal, or rich-UI descriptor data is malformed, or a well-formed `routine_operations` list names an operation outside the decoded `confirm_operations`. The latter refusal names the operation. Rich-UI refusals name the malformed `rich_ui` field. |
| `invalid_capability_grammar` | The capability declaration breaks [`capability-grammar.md`](capability-grammar.md). |
| `invalid_event_declaration` | An event declaration is malformed. |
| `version_unsupported` | `protocol_ver` is not `2`. |
| `reserved_module` | The id is `daemon` (reserved for built-in settings), or the id is reserved (or under a reserved prefix) and the nonce does not match the one the daemon gave the process it spawned. Test: `reserved_module_hello_requires_matching_launch_nonce` (`crates/subc-daemon/src/control/control_tests.rs`). |
| `swap_token_invalid` | A swap is open for this id and the nonce is not the candidate's. |
| `reserved_capability` | The manifest claims a capability reserved to another module id. |
| `duplicate_module_id` | Another registration already holds the id. |
| `invalid_module_id` | The id is unsafe to use in a path (for example it contains a path separator). |

On success the daemon answers `HELLO_ACK` with `negotiated_ver`, the ops it
serves to modules (`subc_ops`), its capabilities (`subc_capabilities`,
[`control-plane.md`](control-plane.md) section 6), the module's storage
descriptor when central storage is configured, and the machine id. An absent
`storage` means no managed storage is configured; an absent `machine_id` means
the daemon predates it, never that the machine has none.

The same reply can carry `system`, the installation's salted system fingerprint
(not the raw hardware or OS id), and two optional times in Unix milliseconds:
`counts_since_ms` is the last time the person finished a decision;
`counts_again_ms` is the last time the person decided that this formerly
replaced computer counts again. A later decision on a copied computer does not
erase `counts_again_ms`. Neither time is present before anyone has decided.
These facts never grant authority. Rust modules read them beside `machine_id`
as `ModuleHandle::system()`, `counts_since_ms()` and `counts_again_ms()`, also
on a resumed connection. See [A copied computer](control-plane.md#a-copied-computer).

After a same-key replacement, a computer taking its place back starts only the
Credential Vault and Connected Devices. Other parts stay stopped until Connected
Devices acknowledges the decision with `machine.account_told` and the matching
`counts_since_ms`. For a route to a held part, `route.open` refuses with
`target_unavailable` and `detail.reason: "computer_needs_sign_in"`.

### 3.1 The manifest

`ModuleManifest` (`crates/subc-protocol/src/manifest.rs`) declares:

- `module_id`, `module_version`, `protocol_ver`.
- Optional `registration_channel`: `true` declares that the program can
  register over the daemon-provided channel.
- Optional `display_name`: the module's human-readable plain-text name, mirrored
  on every `catalog.list` entry for that registration. Apps fall back to the bare
  `module_id` when absent. A name must already be trimmed and contain 1–40 Unicode
  scalar values, no Unicode control characters (general category Cc), and no bidi
  formatting characters U+061C, U+200E, U+200F, U+202A–U+202E or U+2066–U+2069.
  Names are never silently trimmed or truncated. The protocol builder rejects
  invalid names; HELLO refuses them with `invalid_manifest` and a message naming
  `display_name`. Unknown top-level manifest fields remain ignored, so older
  daemons accept manifests containing this field but drop the name.
  Every module should declare `display_name`, so the apps and `ck` show the
  same name for it. `ck` keeps built-in names for the modules it installs
  (`Component::module_display_name` in `crates/subc-core/src/setup/model.rs`)
  and uses them only for a module that doesn't declare a name yet.
- Optional `module_name`: the module's own name, with the spelling and
  capitalization used by its project. Apps can show it alongside
  `display_name` and fall back to `module_id` when absent. Set it with
  `ModuleManifestBuilder::module_name` in Rust or `moduleName` in the
  TypeScript `managementSurfaceManifest` helper. The name follows the same
  plain-text rules as `display_name`. HELLO refuses malformed names with
  `invalid_manifest` and a message naming `module_name`. `catalog.list`
  mirrors it when present; older daemons ignore the field.
- Optional `icon`: a [Lucide icon](https://lucide.dev/icons) name such as `brain`,
  `message-square`, or `shield-check`. Pick the icon that names what the module
  does for the person. The name must be 1–64 characters and match
  `^[a-z0-9]+(-[a-z0-9]+)*$`. Set it with `ModuleManifestBuilder::icon` in Rust
  or `icon` in `managementSurfaceManifest` in TypeScript. HELLO refuses malformed
  names with `invalid_manifest` and a message naming `icon`. The daemon does not
  check the name against Lucide's list. `catalog.list` mirrors the name when
  present; older daemons ignore the field. Apps render it from their own Lucide
  copy and show a generic icon if the name is missing or unknown. The name is
  the whole contract.
- Optional `operation_titles`: a map from declared management operation names to
  human-readable titles. In Rust, declare the operation before calling
  `ModuleManifestBuilder::operation_title`, for example
  `.operation_title("chat.send", "Send a message")?`. In the
  TypeScript management surface helper, set `title: "Send a message"` on the
  operation input. Titles follow the same text rules as `display_name`. Use
  sentence case, start with a verb, and say what the operation does for the person.
  HELLO refuses invalid titles or undeclared operation names with `invalid_manifest`
  and a message naming `operation_titles`. `catalog.list` omits the map when it
  is empty; apps fall back to the operation name when a title is missing.
- Optional `operation_groups`: a map from group ids to objects with a `title`,
  an optional `description`, and a list of `operations`. Group ids contain 1–40
  lowercase ASCII letters, digits, or underscores. Titles follow the same text
  rules as `display_name`. A group must list at least one declared management
  operation; an operation can belong to at most one group. In Rust, pass an
  `OperationGroup::new(title, description, operations)` to
  `ModuleManifestBuilder::operation_group` after declaring the operations. In
  TypeScript, pass `operationGroups` to `managementSurfaceManifest`.
- Optional `operation_requires`: a map from declared management operation names
  to the additional operations they require. Bare names refer to declared
  operations of the same module, and a bare name cannot refer to the requiring
  operation itself. A reference such as `media-provider/upload.begin` names a
  foreign operation. The daemon splits it at the first `/` and checks only that
  neither side is empty. Declare dependencies with
  `ModuleManifestBuilder::operation_requires` after declaring operations, or
  pass `operationRequires` to `managementSurfaceManifest` in TypeScript.
  HELLO refuses invalid groups or dependencies with `invalid_manifest` and
  names the relevant field. Older daemons ignore the new maps.
- Optional `confirm_operations`: management operations of this manifest that
  may be confirmed without a prompt on a trusted desktop app or phone route,
  depending on the daemon's `routine_actions` setting. The module still sends
  `operator.confirm` with `kind: "operation"` and the operation name; being
  listed does not itself grant approval. An empty list declares none; omission
  means the module has not declared a list. A list that is not an array of
  strings, has more than 256 names, repeats a name, or names something other
  than one of the manifest's management operations is dropped. A request that
  must be [answered at this computer](control-plane.md#asking-only-at-this-computer)
  always asks the person, also for a listed operation.
- Optional `routine_operations`: the subset of `confirm_operations` that may
  also skip the prompt on a Direct route (such as `ck` or a script) when
  `routine_actions` is `no_prompt`. Include only actions the person can undo
  and that grant no access, such as renaming an item. Leave out folder approval,
  package installs, deletion and key grants. An absent list means none. A list
  that is not an array of strings, has more than 256 names, or repeats a name
  is dropped without refusing HELLO. A well-formed list naming an operation
  outside the decoded `confirm_operations` instead refuses HELLO with
  `invalid_manifest`; an absent or dropped `confirm_operations` counts as empty.
  SDK manifest builders expose both lists, and `catalog.list` relays them when
  present and not dropped. Older daemons ignore `routine_operations`.
- Optional `hosts_third_party_code`: `false` declares that the module does not
  host third-party code. The daemon treats `true`, omission, and non-boolean
  values as hosting. Code a module runs inside its own reviewed sandbox counts as
  the module's own code when no code outside the reviewed program runs with the
  module's authority: the sandboxed code reaches only what the module's own
  reviewed host functions give it, under limits the module enforces. Code the
  module loads or runs any other way (a plugin in its process, a child program,
  an interpreter with the module's file or network access) is third-party code.
  A module declaring `phone_operations` must also declare
  `hosts_third_party_code: false` to have its requested operations published for
  device grants, and its HELLO must be bound to a supervised spawn. See
  [Provider declarations for paired devices](control-plane.md#provider-declarations-for-paired-devices).
- `provides`: roles the module serves. The set is closed:
  `tool_provider` (tools with schemas, execution mode and concurrency),
  `management_surface` (operations, config schema, observability),
  `internal_service` (a named service), and `pipeline_stage`, which is never
  routable. A client can open a route only to a role the module provides.
  Write each operation's optional `description` as one plain sentence saying what
  it does for the person. Leave out ids, module names, wire terms, and implementation
  notes. The description's wire shape and validation are unchanged.
- `consumes`: what the module calls (`tool_client`, `llm_client`,
  `service_client`).
- `capabilities`: `provides`, `requires` (each `required` or `optional`) and
  `must_never_reach`. The daemon refuses a route whose opener's
  `must_never_reach` covers the target (`capability_forbidden`), reports
  unmet required capabilities in `server.describe`, and while a required
  capability is unprovided refuses routes to the module with the retryable
  `module_warming` (`detail.reason: "required_capability_unprovided"`). See [`capability-grammar.md`](capability-grammar.md)
  and [`machine-id-and-required-capabilities.md`](machine-id-and-required-capabilities.md).
  Set it with `ModuleManifestBuilder::capabilities` in Rust or the manifest's
  `capabilities` in TypeScript, where `SubcProvider.connect()` checks the same
  grammar before it connects. A module that serves agent tools provides
  `tool-provider/v1` beside its `tool_provider` role, so that other modules find it.
  A capability name means the same thing in every module that declares it, so
  new names are agreed with the subconscious maintainers before a module ships
  them. Names that other modules' settings may point at with `x-ck-requires`:

  | Name | Meaning | Declared by |
  | --- | --- | --- |
  | `backup/v1` | Backup and Restore is installed on this computer. | Backup and Restore (`engram`) |
  | `connected-devices/v1` | Connected Devices is installed on this computer. | Connected Devices (`callosum`) |
  | `message-bus/v1` | Runs the local message bus and issues bus credentials. | Message Bus (`ckbus`) |
  | `web-search/v1` | Serves the `web_search` agent tool: web search through the person's search provider keys. | Service Connections (`plexus`) |

  When adding a capability name here, also add it to the daemon's [built-in module list](../crates/subc-daemon/src/cortexkit_modules.rs).
- `ready`: absent or `true` means routable now. `false` means registered but
  warming: `route.open` is refused with a retryable code until the module sends
  `catalog.update` with `ready: true`. Test:
  `declared_not_ready_refuses_without_relay_until_catalog_update_marks_ready` (`crates/subc-core/tests/catalog_update.rs`).
- `events`, `self_signals`, `provenance` (build commit, lock digest, wire crate
  version, launch-nonce source) and `trust_tier`: descriptive, relayed to
  readers, and not used for routing.
  Each event declaration may include a `body_schema`: a JSON Schema object
  describing the body served by the publisher's `events_get`. The publisher
  writes it and keeps it in sync with its real event bodies. If present, it
  must be an object of at most 8192 bytes when serialized as compact JSON;
  otherwise HELLO is refused with `invalid_event_declaration`. The daemon
  relays the object unchanged in `catalog.list`. It does not interpret the
  schema or validate bodies against it.
- Optional `rich_ui`: an opaque descriptor with `schema` (1–64 bytes from
  `[a-z0-9._/-]`), `manifest_digest` (`sha256:` plus 64 lowercase hex digits),
  `bytes` (1–16,777,216), and `chunks` (1–1,024). The daemon checks these
  bounds and lexical forms at HELLO and rechecks the descriptor stored for the
  registration before applying `catalog.update`. It does not fetch or interpret
  the described manifest. The descriptor remains fixed for the registration's
  lifetime: `catalog.update` cannot accept or change it.
- Optional `hooks`: what the module does in chats. A module that doesn't declare
  it takes no part in them; see [below](#32-what-a-module-does-in-chats).

#### Tool tags

Use the optional `tool_tags` object to attach capability tags to bare tool names.
For example, `"tool_tags": {"read": ["code.read/v1", "sample:host_group.files/v1", "sample:host_group.search/v1"]}`.
Use a defined shared tag such as `code.read/v1`, or a custom tag of the form
`<namespace>:<name>/v<number>`. A tool can have up to 16 different tags.
The manifest accepts well-formed `host_group.<name>/v<number>` tags with or without a namespace.

Use `host_group.files/v1`, `host_group.commands/v1` or `host_group.search/v1`
for tools in those app groups. A namespace prefix is optional. The MCP gateway
hides these tools by default from outside apps. Other consumers can use the tags
for discovery. An invalid entry is logged and left out of the catalog; it doesn't
affect registration or other entries. Older daemons ignore the member.

### 3.2 What a module does in chats

A module can take part in chats: read messages, add to them or change them, see
what tools return, and stop a tool call. Such a module says beforehand what it
does, with `hooks` in its manifest:

```json
"hooks": [
  {"hook": "pre_user", "ops": ["replace"], "on_unavailable": "pass"},
  {"hook": "post_tool", "ops": ["replace", "replace_structured"], "tools": ["bash"], "reads_structured": true},
  {"hook": "pre_tool", "phase": "validate", "tools": ["bash", "write"]}
]
```

Why to write it, and what it means:

- **Nothing happens in a chat before the person has said yes.** The person sees
  this list on a card and allows it there. A module that doesn't declare what it
  does isn't asked about, and takes no part.
- **An update that wants more asks again.** Declare what the module really uses,
  not what it may need one day: every entry is something the person has to agree to.
- **The list is a promise, not a protection against a bad program.** A module
  runs as a program of its own with the person's rights, and the list doesn't
  restrain it. It says what an honest module does.

| Member | Values | Where |
| --- | --- | --- |
| `hook` | `pre_user` (a user message, before the model reads it), `post_assistant` (an answer, once it is complete), `pre_tool` (a tool call, before it runs), `post_tool` (what a tool returned) | Always. |
| `ops` | `prepend`, `append`, `replace`, and `replace_structured` on `post_tool` | Required on every hook but `pre_tool`, where it doesn't belong. An empty list means that the module only reads. `replace_structured` needs `reads_structured: true` in the same entry; without it the list is malformed. |
| `phase` | `mutate` (may change the call's input), `validate` (may stop the call), `approve` (may ask the person) | Required on `pre_tool`, and only there. Two phases are two entries. |
| `tools` | Tool names | Only on `pre_tool` and `post_tool`. Leave it out for every tool; an empty list is malformed. |
| `reads_structured` | `true`: the module also gets the data that a tool returns for programs (`structuredContent`), which can hold more than the text. `false`: it gets the text only. | Optional, only on `post_tool`. Without it, `false` applies. The service serves it as declared. |
| `on_unavailable` | `pass` (the chat goes on without the module), `refuse` (what the entry covers is refused) | Optional. It says what happens while the module isn't running. Without it, `refuse` applies, except on `post_assistant`, where it is always `pass` and `refuse` is malformed. The service serves only what was declared and doesn't fill in the default. |

The names are those of the public contract `step-transform-provider/v2` (crate
`cortexkit-role-step-transform-provider`). They are open strings: the service
doesn't interpret the list, and serves an entry with a name or a member that it
doesn't know as it stands. The reader decides what to do with it.

The service checks the shape only: the types, the rules in the "Where" column
for the hooks in the table, and that no two entries are the same. A list has at
most 32 entries, an entry at most 256 tools, and a name 1 to 128 bytes.

**A list that breaks a rule doesn't cost the module its registration.** The
service logs a warning with the reason, and the catalog says in place of the
list that it can't be read. A reader then leaves the module out of chats. No
entry of a broken list counts, also not the correct ones.

`"hooks": []` says that the module takes no part in chats. Without the member it
has said nothing, and older services drop the member. `catalog.update` can't
change the list: it stays until the module registers again.

A module that has hooks but no tools still declares the `tool_provider` role,
with an empty `tools` list. Runners call its hooks over a `tool_provider` route,
and the service opens that route only to a module that provides the role. An
empty list is valid, and nothing of the module then shows up among the tools.

In Rust, build the list with `HookEntry` and `ModuleHooks` and pass it to
`ModuleManifestBuilder::hooks`; the constructors refuse a wrong shape. In
TypeScript, set `hooks` in the manifest; `SubcProvider.connect()` refuses a wrong
shape with `invalid_manifest`. `ck catalog <module-id>` shows the list in plain
sentences. For readers, see
[What a module declares about chats](control-plane.md#what-a-module-declares-about-chats).

Beside the module's own claims, a card needs facts that the service knows. Any
authenticated client connection can read them, also one that a module opened:

| Fact | Where a reader finds it | Whose word it is |
| --- | --- | --- |
| Id | `module_id` in `catalog.list` | The service's: one id has one registration. |
| Name | `display_name` and `module_name` in `catalog.list`; without them, use the id | The module's own claim. |
| Path of the program | `daemon_observed.spawned_from` in `supervisor.provenance`, for a running module only. For a script module it is the runner (`ck-script-runner-…`), so show the script instead. | The service's, as it started the program. |
| Script | `script.path` in `supervisor.list`, for a script module, also while it is stopped | The service's current settings. It is the script that is running if `pending_reload.spec.status` in the same row is `match`. |
| Started by the service | `nonce_verified: true` in `catalog.list`: the registration is bound to a process that the service started. Left out otherwise, and for a module that isn't running. | The service's. |
| First-party mark | `first_party` in `catalog.list`, for a running module only; see [First-party mark](#first-party-mark) | The service's. |

## 4. Routes: `route.bind`

When a client opens a route, the daemon sends the module a `route.bind` on
channel 0 and waits up to `route_bind_relay_timeout_ms` (default 12 s) for the
reply, answering the opener `module_timeout` if none comes. After three
consecutive full-budget timeouts, the daemon refuses new routes to that module
with `module_timeout` for 20 seconds without relaying, then lets one probe through
(`DEFAULT_ROUTE_BIND_BREAKER_THRESHOLD` and `DEFAULT_ROUTE_BIND_BREAKER_COOLDOWN`
in `crates/subc-daemon/src/control/route_open.rs`).

The bind carries:

| Field | Who vouches for it | Use it for |
| --- | --- | --- |
| `route_channel`, `epoch` | The daemon. | Stamping every frame on this route. |
| `principal` | The daemon. `reserved` with a `module_id` when the opener proved a launch nonce the daemon minted; `direct` when the opener presented none. `unverified` is reserved vocabulary the daemon does not send. | Caller identity for authorization. Absent means unattested. A principal alone does not establish first-party status. |
| `scope` | The daemon, from the scope owner's synced record. | Acting under the scope's authority; fixed for the route's life. See [`scopes.md`](scopes.md). |
| `call_mode` | The daemon, sent only to modules providing `call-modes/v1`. | Choosing call semantics. Refuse an unknown mode. |
| `identity` (`project_root`, `harness`, `session`, `project_id`) | Nobody. The caller chose it. | Scoping and attribution, never authorization. |
| `consumer_capabilities`, `role_versions` | Nobody. | Choosing which optional behaviours and role versions to speak. |
| `admission_facts` | The configured carrier module. | Whatever the carrier and target agree. |

Both SDKs hand these fields to the module's bind handler as `RouteBindRequest`
(`on_bind` in Rust, `onBind` in TypeScript). `scope` is absent when the daemon
sent none; neither SDK fills it in. When a bind carries a `scope` or
`role_versions` that the SDK can't decode, it refuses the bind with
`invalid_request` without calling the handler, and the module's other routes keep
working. `call_mode` is derived from `scope` when the daemon sends none.

Optional peer facts sit beside these fields in the same bind body. Rust modules
decode them as `subc_protocol::peer::RouteBindPeer`; the Rust SDK exposes them
on `RouteBindRequest.peer`, and the TypeScript SDK directly on `RouteBindRequest`:

- `observed_peer` requires `observed-peer/v1` in the target manifest's
  `capabilities.provides`. It reports the daemon's connection observation,
  possibly `unobserved`.
- `operator_app` requires `operator-app/v1` and daemon recognition of an operator
  app under its platform policy. It records recognition, not permission to act
  on the person's behalf. See [Linux operator-app trust and limits](#linux-operator-app-trust-and-limits).
- `caller` requires `caller-attestation/v1`. An absent or incomplete attestation
  does not establish the opener as first-party. For a proven supervised caller,
  the daemon can hold the open while registration and the first-party mark are
  still pending, including after an in-place upgrade. If the latest health
  probe answered without reporting ready, the daemon does not wait. It also
  binds with the facts it has when the wait reaches its limit of up to five seconds.
  On binds to the vault, the
  daemon also stamps `caller.settings_credentials` for a reserved module opener
  when settings approval is switched on (the configuration store has been
  stamped with `config.stamp`, see [control-plane.md](control-plane.md)). `refs` contains the sorted, unique
  `vault_ref` strings from values marked `x-ck-kind: credential_ref` in the
  opener's approved effective settings, including any layers for the stamped
  project scope. Without an approved project view, the daemon uses the
  module's approved user view. `generation` is the revision those values came from.
  An empty `refs` list means those settings name no keys; omission means the
  daemon is not attesting to any settings, not that the opener names no keys.
- `peer_build` requires `peer-build/v1` in the captured target manifest. The
  daemon sends only `"production"`, only when the opener is `reserved:callosum`
  and its phone session's build claim was exactly `production`. Other openers,
  absent claims and other values produce no key. This is the honoured phone
  build fact, not the opener's raw identity claim; `build_class` itself never
  appears in bind bytes. The Rust SDK also exposes `peer_build()`.

- `confined` requires `peer-confined/v1` in the target manifest and is sent on every bind of a `direct` opener. It says whether the
  process behind the opener's connection runs inside a sandbox: `"yes"`, `"no"` or `"unknown"` (the process couldn't be found or
  examined). A program that a Fonso starts under AFT's sandbox is `"yes"`, and it can't leave the sandbox by starting
  another program or by letting its parent end. The daemon looks once, when the connection first opens a route to such a module.
  A check that does not finish within two seconds is `"unknown"`.
  - macOS: a Seatbelt profile applies to the process (`sandbox_check`).
  - Linux: `NoNewPrivs: 1` is set on the process and not on the daemon, it has another user or mount namespace than the daemon, or its cgroup path has an
    `aft.slice` component. Where the daemon has the flag, too, as in a container started with `no-new-privileges`, a process that shows only the flag is `"unknown"`.
  - Windows: the process has an AppContainer token.

  `"no"` proves nothing about who started the program: a command that the person allowed outside the sandbox can be `"no"`, too.
  An app that the system itself confines, such as a terminal inside a Flatpak, is `"yes"`; tell the person to start it from an ordinary terminal.

Absent peer facts are omitted, never `null`. Targets that do not opt in to a
peer fact retain their existing bind bytes. A daemon advertises support
for peer-build delivery as `peer-build/v1` in HELLO_ACK `subc_capabilities`.
Tests: `peer_build_production_reaches_opted_in_target` (`crates/subc-daemon/src/peer_manifest_tests.rs`),
`peer_build_requires_opt_in_and_callosums_exact_production_claim` (`crates/subc-daemon/src/peer_manifest_tests.rs`), and
`peer_build_is_advertised_in_hello_ack` (`crates/subc-daemon/src/peer_manifest_tests.rs`).

Reply with an empty `route.bind` response to accept. Reply with an `ERROR` to
refuse; the daemon relays it to the opener unchanged. Nothing is forwarded on
the route until the module accepts. See [`principal.md`](principal.md) for the
principal's full contract.

A module may send requests to the client on a bound route; see
[`reverse-requests.md`](reverse-requests.md).

Module-to-client delivery shares a bounded queue across the client's routes.
If it is full, an atomic backlog age older than 250 ms closes the client
immediately; otherwise the daemon waits only for the remaining part of that
250 ms grace, closing if no room frees up. Keep pushes and replies small and
expect disconnects from stopped readers. GOODBYE and oversized-reply replacement
errors use the same grace; frames too large to fit alone have separate handling.
See [client connection limits](concurrency-and-time-limits.md#12-client-connections).
The age follows the writer's current frame (or the frame that made the queue
non-empty); it can be one frame older than the true head between writes.

### A yes that must come from a person at this computer

`operator.confirm` can also be answered on a paired phone or by a shortcut. When a
module needs a person at this computer, for example before it signs with a key of
this computer, it calls `ModuleHandle::confirm_at_this_computer`:

```rust
let answer = handle
    .confirm_at_this_computer("Unlock the approval key", &ctx.route_handle(), None)
    .await?;
if answer.is_from_person_at_this_computer() {
    // Sign.
}
```

`Ok` alone doesn't prove that a person was there, because test settings can approve
without a prompt. A service that is too old gets no request, and the call returns
`OperatorConfirmError::Unsupported`. Don't ask in another way then: that yes could
come from another device. See
[control-plane.md](control-plane.md#asking-only-at-this-computer) for the request
and the reply.

### Words beside a confirmation summary

When `HELLO_ACK.subc_capabilities` lists `operator-confirm-words/v1`, a module
can send an optional `words` phrase with `operator.confirm`. Always send the
English `summary`, exactly as the phrase's English system reason reads. If the
service cannot use the phrase, confirmation proceeds with the summary. See the
[wire contract](control-plane.md#words-for-the-system-window).

A paired-device relay that declares `presence-request-words/v1` can receive
`words` beside `summary` in any `presence.request`, including one with a full
review. Pass `words` only to a device that can read them; otherwise omit them.
Never refuse a request because of its words. Keep `summary` and any full review
unchanged. The Rust `PresenceRequest` and `AnyDevicePresenceRequest` readers
ignore malformed words, and the [relay samples](../vectors/operator-confirm-words-v1/README.md)
show the optional member on the wire.

### Verify it's you in a command's terminal

On a Linux computer without a screen, the person confirms a module's
`operator.confirm` with the account's password, typed into the terminal of the
command that opened the route. If that command called one module and that module
called another, the second module can use `asked_over` to ask in the command's
terminal. The first module passes along the channel and epoch it received in
`route.bind` from the daemon, not the numbers on the command's connection.
A command-line program of a module (`ck-<name>`) has to get its terminal ready:

```rust
// On the main thread, before it connects.
let confirm = subc_client_rs::terminal_confirm::enable();
// Connect, send the request, wait for the answer.
drop(confirm); // Before printing the result.
```

It does nothing on macOS and Windows, on a desktop whose window asks, and without a
terminal. The command must

- open its route from the same process, because the question is asked about the
  process that holds the connection;
- connect with `SubcConsumer::connect_local` if it hides itself from other programs of
  the same account (`PR_SET_DUMPABLE` 0): over TCP, the daemon can't find such a process;
- neither read the terminal nor draw on it while a request is open, because the
  person types a password then;
- end soon after a refusal, because a question that nobody answered in time stays on
  the terminal until the command ends.

`ck` hands `ck <name>` over with the terminal ready only for commands on its own list,
each checked with its owner. A program that calls `enable` itself notices that and
starts no second agent. Before a command shows a code or starts something that ends
in this question, it reads
[`server.describe.operator_prompt`](control-plane.md#can-the-person-confirm-here)
and shows its `message` if the state isn't `ready`.

The [`operator.confirm` request](control-plane.md#51-operatorconfirm) includes:

- `summary`: the write the module is asking the person to approve.
- `route_channel` and `route_epoch`: the asking module's route, as numbered on
  its own connection.
- `asked_over` (optional): `{ "route_channel": ..., "route_epoch": ... }` as
  numbered on the opener module's current registration connection. Use
  `OperatorConfirmRequest::with_asked_over` in Rust. Only a live, unscoped route
  opened by a direct local program qualifies. A missing, malformed, or ineligible
  `asked_over` leaves the usual prompt unchanged. A valid one changes the
  program the prompt is about, not who may ask or which shortcut applies. The
  service enforces `dangerous_from_terminal` on both routes and withdraws the
  question if either route closes.

### Verify it's you on an account without a password

Nobody can confirm an `operator.confirm` with a password that doesn't exist. The
daemon then refuses with `operator_presence_unavailable` and `detail.reason`
[`account_without_password`](control-plane.md#account-without-password); in Rust it is
`OperatorConfirmError::PresenceAccountWithoutPassword`. This is not a "no": tell the
person to set a password first. The error's text says how.

Nothing but the daemon's own `confirmed` confirms. Never ask for a typed "yes" when
the daemon answers that it couldn't ask.

### First-party mark

`first_party: true` identifies a ready, supervised spawn whose running image
the daemon verified as an admitted release (`origin: release`) or a verified
placement on a development daemon (`origin: development`). The spawn's own
HELLO must declare `hosts_third_party_code: false`; `origin` alone does not
establish the mark. The mark appears in `catalog.list` and on binds for the
spawn as an own caller or as a spawn target, not for brokered or relay callers
or `prefix` targets.

On activation, the approved declarations are exactly the spawn's
HELLO-requested entries, except for a development build on a stamped store: a
person approves those. `approved_declarations_digest`
is the digest of that set. An own-caller bind to a provider in the set
includes the provider's entry in `caller.declaration` and its digest in
`caller.declaration_digest`. Before activation and after lowering, the
approved set and its digest are empty, and the bind omits the entry and its
digest. Requested and effective declarations do not change.

The daemon publishes the mark before draining and closing any route that the
spawn opened as its own caller to a provider in its approved declarations
before it was marked. Other routes stay open, and the spawn's authority epoch
does not change. Shortly after becoming ready, modules should expect the SDK
to reopen each affected route once, with the mark and the provider's entry.

A lowered spawn shows `origin: other` and `first_party: false` in the catalog
and on subsequent own-caller binds. Lowering closes that spawn's routes. See
[the operating limits](operating-the-daemon.md#first-party-mark).

### Linux operator-app trust and limits

On Linux, `operator_app` on a bind means the daemon
identified the local socket peer as the `alfonso-desktop` process it launched
from a sealed image matching either the signed release index or a local test
build recorded with `ck app trust` and approved with Verify it's you (polkit)
when opened.
That approval lasts until the daemon restarts or the record is removed or
changed. The kernel must still
identify that peer, restrict ptrace, and show that the non-root app made
itself non-dumpable. A later bind on the same connection can lose the stamp
if a condition no longer holds. The app can see why in `connection.describe`'s
`linux_app` diagnostic; the module never receives that field. See the
[Linux launch and stamp reason tables](control-plane.md#linux-operator-app).
Releases are admitted from version 0.2.0 on. The person's explicit test-build
approval is separate. A test build never becomes the trusted desktop reviewer
for daemon settings; only a release build can. Revoking the approval with `ck app untrust`
closes every daemon connection of the launch it approved, which ends the
routes bound on them, and a bind that was verified before the revocation does
not attach the stamp. A `route.bind` already queued to the module when the
revocation lands can still carry `operator_app`; the module then sees the
connection close. A program that can rewrite the user's daemon data folder
can insert a trust record without the `ck app trust` prompt, but the launch
still needs the held-image check and the in-memory approval.

The stamp defends against a same-user program that tampers with the kept
index pair or installed app, or connects to the daemon socket posing as the
app. It assumes that program does not modify the per-user daemon binaries
in `<data>/bin`, the CLI in `<data>/cmd`, the daemon's user unit or its
environment, or library configuration files in the user's home.

The stamp does not defend against:

- Root, or a same-user program that changes those binaries, the CLI, or the
  daemon's user unit or environment and can force a restart.
- Same-user input injection on X11, or control of the app's UI via the AT-SPI
  accessibility bus, including on Wayland.
- Same-user calls to actions the app exports on the session bus, such as
  GApplication's `org.gtk.Actions`.
- Library configuration in the user's home that loads code into a helper
  process. The daemon checks only the digest of the app's main executable.
  The app itself starts Vulkan without consulting loader layers, and the
  daemon also sets `VK_LOADER_LAYERS_DISABLE=~implicit~` on every launch,
  release or test build. That variable covers implicit layers only, and
  loaders older than 1.3.234 ignore it. Driver manifests are not covered; in
  its loader-free mode the app reads only the root-owned system driver
  manifests. The daemon sets `XDG_DATA_DIRS` to the system's own folders and
  doesn't pass on the session's value, which could name more of them. GTK and GStreamer run only in the app's page-view
  helper, which clears its environment to its own allowlist; hardening that
  helper against GTK 3 `settings.ini` modules and GStreamer user plugins is
  the app's job, not the daemon's.

The daemon refuses the stamp while the app is being traced (`TracerPid` in
`/proc/<pid>/status` must be 0). The stamp assumes the app never replaces its
own process image; the desktop owner confirms it does not. `execve` resets the
dumpable flag, so a new image is unstamped until it makes itself non-dumpable
again. The daemon cannot compare `/proc/<pid>/exe` with the launched image:
reading it for a non-dumpable process needs `CAP_SYS_PTRACE`. Only code
already running in the app can make it `execve`, and an outside same-user
program cannot get code in while ptrace is refused, so that comparison would
add nothing here. The app's daemon socket must be close-on-exec and never
passed to another process. The kernel identifies the process that connected,
not who uses the socket later.

Starting and tracking the app needs `pidfd_open` (Linux 5.3), `waitid` on a
pidfd (5.4) and `close_range` (5.9), so Linux 5.9 is the oldest kernel on which
`app.open` works.

Launch entries are kept only in daemon memory. On restart, service cleanup
can stop an app launched directly. An app in its own scope can keep running,
but it is never a candidate for the new daemon. With no entry for it,
`app.open` can start a second instance. To regain the stamp, reopen through
`ck app open alfonso-desktop`.

#### Recognising the app before Linux 6.5

`SO_PEERPIDFD` gives the daemon a handle for the process that opened a
connection. Older kernels have only `SO_PEERCRED`: the PID and the uid that the
process had when it connected. A PID alone proves nothing, because the kernel
gives it to another process after the first one ended. The daemon accepts it for
the app only when `SO_PEERPIDFD` answers `ENOPROTOOPT`, and only with all of
this:

- The PID is that of the app the daemon launched, and the uid is the daemon's.
- The app is still alive by the daemon's own pidfd for its child. The daemon is
  the parent and hasn't reaped it, so no other process has had this PID since
  the launch.
- The connection was made after the app's process existed. Otherwise a program
  that had the same PID before could have connected, handed the open connection
  to another program and ended.

For the last condition, the local socket's accept loop gives every connection a
number. A launch asks for a new number when the app's process exists but is
still held before its `execve`. The accept loop then accepts until the kernel
answers `EAGAIN`, and only then raises the number and lets the launch go on. The
kernel records the PID and queues the connection before `connect` returns, so
every connection made before the process existed has a lower number than the
launch and is never the app's. No clock is involved.

On these kernels the daemon also takes the account of a local connection from
`SO_PEERCRED`, for operations that only the owner may ask for (settings, the
vault's policy key, trusted app builds). `observed_peer` in a bind stays
`unobserved`. Modules can't resume over an in-place upgrade of the daemon there,
because that needs the pinned process; they start again instead.

All other stamp conditions are the same on every kernel. The numbers live in
daemon memory like the launch entries. An in-place upgrade closes every local
connection and drops both; the new daemon counts anew for its own launches.

### Windows operator-app trust and limits

The Windows stamp also requires a daemon launch, not merely a process with a
matching name. The daemon refuses an executable on a network or other
non-fixed drive or under a reparse point. It copies the held executable into a
new folder under `<data>/app-launch`, which must also be on a fixed drive.
Nothing else can open the copy while it is written. Before the daemon lets go
of the writing handle, it seals the copy so the same user can only read, run
and delete it, and seals the folder so nothing can be added to it. The folder
is the app's DLL folder. The daemon then holds the copy open against writes
and deletion and checks its digest against the signed release index or an
approved test digest. It also holds every folder from the copy's up to the
data home (normally `AppData\Local`) against renaming, from before the process
is created until the image check.

The daemon starts that copy suspended outside its job. Process and thread
DACLs let another program running as the same user only query, wait for and
terminate the app. That program cannot write the app's memory, start a thread
in it, duplicate its handles, change its information or rewrite its DACL.
Creation-time mitigation policies disable legacy extension points (AppInit
DLLs, legacy global window hooks, legacy IMEs and Winsock LSPs). They also
make the loader prefer System32 over the application folder and refuse images
from remote shares or with a low mandatory label. Before resuming, the daemon
checks the DACLs and the policies. It also checks that the image path the
kernel reports for the process opens to the held copy. Because the copy is
sealed and held, and the folders above it cannot be renamed, that path names
the hashed bytes.

The app gets an environment allowlist, not the daemon's environment.
`SystemRoot`, `windir`, the program-files and common-files folders and
`ProgramData` come from the system, not the environment, and `PATH` names only
the Windows system folders. Later local connections are matched to the live
process incarnation, by pid and by the process creation time recorded when
the pipe connection was accepted. Releases are admitted from version 0.2.0 on;
explicitly approved test builds don't depend on that. A test build never
becomes the trusted desktop reviewer for daemon settings; only a release build
can. A test build asks you to verify it's you when opened, even if a program
inserted a trust record by rewriting the daemon's data folder. The approval
lasts until the daemon restarts or the record is removed or changed.
Restarting the daemon also forgets the launch entry. Revoking a test build closes
the connections of its launch. See [the trust commands and storage rules](control-plane.md#apptrust-apptrusted-and-appuntrust).

The Windows stamp does not defend against:

- Root's equivalent: an administrator, or any process with `SeDebugPrivilege`
  enabled, which bypasses the process DACL.
- Per-user registrations the app's own code loads: text services (TSF) and
  input methods registered for this user, and COM classes registered under
  `HKEY_CURRENT_USER`. The extension-point policy covers AppInit DLLs, legacy
  global hooks, legacy IMEs and Winsock LSPs, not these.
- Threads the app creates after it resumes. They get the token's default
  DACL, so another program running as the same user can open them, for
  example to change a thread's context. Only the primary thread is created
  and checked with the protected DACL.
- Code the app loads from per-user folders it is pointed at. `APPDATA`,
  `LOCALAPPDATA`, `TEMP` and the profile folders still come from the user's
  environment.
- A program that hands on a pipe it opened. The match binds the process that
  opened the pipe, not who uses the handle later. The creation-time check
  refuses a process that reused the opener's pid after the opener exited.

## 5. Health

The daemon probes only modules that list `health.check` in `control_ops`;
an operator probe (`supervisor.health_probe`) of any other module is refused
`health_not_advertised`. After an active module registers, the daemon can ask
it whether it is ready at about 0.3, 1, 3, 8 and 15 seconds, with a small
per-module offset. Only an `ok` reply counts: it records health and lets an
otherwise eligible spawn earn its first-party mark, which tells providers they
can apply the module's approved grants. Other replies and silence do not count
as health failures. The daemon stops asking early after an `ok` or when the
first normal probe is due.

The normal schedule is unchanged: the first probe waits `cadence_ms` plus
jitter after registration (about 30–33 seconds by default). A normal probe
waits `deadline_ms` for an answer. After `failure_threshold` consecutive
missed deadlines the module is unresponsive, and the daemon restarts it. A
reply's `status` is `ok`, `degraded` or `failing`; `on_degraded` and
`on_failing` choose `report`, `restart` or `alert`. A health-triggered restart
spends the crash budget like a crash. `metrics` larger than 16 KiB are
replaced in the stored report by `{"truncated": true, "original_bytes": N}`;
the status still applies (`MAX_HEALTH_METRICS_BYTES` in
`crates/subc-daemon/src/supervise/health_probe.rs`).

`detail` is the module's note for operators and may hold ids, counters or
JSON. A reply may also carry an optional `summary`: one plain sentence for a
person, saying what the state means for them and what to do, if anything. The
rule for `summary`:

- At most 200 Unicode scalar values, and not empty.
- No control characters and no line breaks.
- No JSON: no `{` or `[`.
- It may end with one `ck …` command in backticks, optionally followed by `.`,
  `!` or `?`. No other backticks.

The daemon relays a `summary` that passes the rule unchanged to
`supervisor.health` and `supervisor.health_probe`. It drops one that breaks the
rule, logs the reason (not the text) once per module per reason, and still
counts the rest of the reply. A healthy module usually sends no `summary`. The
apps and `ck` show `summary` as the module's health line; without one they show
a fixed line for the status, and `detail` only when a person asks for details.
Older daemons ignore the field. The Rust SDK sets it with
`HealthReport::with_summary`, the TypeScript SDK with `HealthReport.summary`.

A reply may also carry optional structured `causes` beside `summary` for
translated readers (see [health.md](health.md) for limits and relaying). Send
`summary` as well for `ck` text output and readers that don't use causes. In
Rust, override `ModuleHandler::health_answer` instead of `health` to attach
causes; in TypeScript, return `causes` from the existing health callback.

The reply must come from in-memory state and must not wait on anything that a
busy module also waits on. [`health-path-rule.md`](health-path-rule.md) states
that rule, and [`health.md`](health.md) the probing and escalation design.

A module that has never been probed reports no `last_probe_ms`; that means
"never probed", not "probed long ago".

## 6. Crashes and the restart budget

A module that exits unexpectedly is respawned after a backoff that starts at
`backoff_ms` and grows tenfold with each recent crash, capped at
`max_backoff_ms` (`delay_for_restart` in `crates/subc-daemon/src/supervise/crash_budget.rs`). At most `max_restarts`
crashes are restarted within `window_secs`; past that the module stays down
and `route.closed` reports `terminal: true`. An operator restart, reload or
re-enable clears the crash count. Tests: `route_closed_crash_at_max_minus_one_is_non_terminal` (`crates/subc-core/tests/forwarding.rs`)
and `route_closed_crash_at_max_is_terminal` (`crates/subc-core/tests/forwarding.rs`).

If the daemon itself dies, its next start ends every child recorded in the
previous daemon's `live-children.json` that is still the same process before
spawning new ones ([`data-model.md`](data-model.md) section 3). A recorded process
that it can't make sure of isn't ended, and its module waits until it is gone. That
happens on macOS when an update replaced the module's app meanwhile
([macOS module privacy identity](macos-privacy-identity.md#signing-and-operator-visibility)).

## 7. Stopping, draining and swapping

### Daemon shutdown

A graceful daemon stop or restart first gives supervised
primaries that declared `drain-daemon-shutdown/v2` in HELLO
`module_capabilities` up to 20 seconds to finish running tool calls. The daemon
sends those primaries `module.draining` with reason `daemon_shutdown`,
`accepting: true`, and an absolute `deadline_ms`. Every other module keeps
serving normally during this wait, including requests from those primaries.

After a `daemon_shutdown` notice that carries `accepting: true`, send
`module.drain_ready` on the registered primary's channel 0 as soon as running
tool calls finish or have been handed back. The daemon moves on as soon as
every participating primary is ready, disconnects, or exits, or after the 20 s
deadline. A primary already draining for a module restart or reload keeps its
ordinary drain and does not hold up this phase. Either token may be declared on
its own; v2 also counts as v1. A v1-only module never adds a wait.

The daemon then closes admission and performs its usual forwarding drain. It
tries to send all other module connections `module.draining` with the absolute
`deadline_ms`, within a 500 ms notice budget, then gives forwarding up to 2 s
to drain before GOODBYE and EOF. On Windows this holds when `ck` stops or
restarts the daemon. If the daemon's process is ended from outside, for example
with `schtasks /End` or Task Manager, there is no notice and every module's
process ends with it.

For those ordinary notices, when a planned restart was announced within the last
120 seconds, the reason is
`daemon_shutdown` for a supervised primary that listed `drain-daemon-shutdown/v1`
in HELLO `module_capabilities`, and `restart` for every other connection,
including self-connecting and prefix modules. This is a HELLO capability, not a
manifest `capabilities.provides` entry. Rust modules can declare it with
`ServeOptions::with_drain_daemon_shutdown(true)`. The announcement window is
measured on a clock that keeps counting while the computer sleeps. `ck
upgrade` and `ck setup` announce before they restart the daemon, and scripts can
announce with the script-only command `ck daemon announce-restart`. A later
announcement replaces an earlier one. Without a live announcement the reason is
`disable`: the daemon cannot promise that the module is coming back.

Modules should stop accepting work and seal for shutdown on these notices, but
may preserve long-running work across `restart` as they do for a module restart.
Treat both `disable` and `daemon_shutdown` as a stop: processes you keep across
your own restarts end now. A connection that ends without `module.draining`,
because the notice failed, the platform sends none, or the daemon died, must
also be treated as a stop. Clients never receive `daemon_shutdown` in
`route.closing` or `route.closed`; during daemon shutdown those still carry
`restart`.

### Daemon upgrade in place

On macOS and Linux, `ck daemon upgrade --in-place` replaces the running daemon
with a newer build in the same process, carrying eligible modules. A module
opts in by listing `live-upgrade/v1` in its HELLO `module_capabilities`. Its
HELLO_ACK then carries a `resume_token`: 32 random bytes, unpadded base64url,
good for one reconnect. Keep the newest one in memory only.

Before the switch the daemon sends each module selected for adoption `module.upgrading`
with `reconnect_by_ms`, an absolute Unix-millisecond deadline. Convert it once
to a monotonic deadline and treat it as a ceiling. Then the connection ends.
The module keeps running, with its stores, caches and in-flight work. It
reconnects to the daemon's local socket (the Unix socket named in the
connection file) before the deadline, with a HELLO that carries the
`resume_token` in place of a launch nonce. The new daemon accepts it only from
the same process (pid and start time) with the same declarations. The resume
HELLO registers the module like a first HELLO: its manifest's `ready` takes
effect at once, so a module that declares its providers in HELLO needs no
`catalog.update`. The new daemon holds none of the module's scope records, and
every scoped route that names one is refused until they return, so a scope
owner sends `scope.sync` first. Then it reads its settings again and sends any
`catalog.update` it normally sends. Everything that lived on the old
connection, such as routes, watches and subscriptions, must be opened again.

After the primary resumes, new consumer connections can still use the spawn's
launch nonce to attest `route.open`, even if the primary originally registered
over its inherited registration channel. This does not allow the launch nonce
to replace the resume token in HELLO.

A carried module can regain its first-party mark after the resume ACK if its launch evidence matches the adopted process and still
qualifies under the new daemon's release index or development placement record.

While the switch is in progress, the daemon refuses new requests with
`module_reloading` and `detail.reason: "daemon_upgrade"`, a code that proves
the request was never delivered, so it is safe to resend. A call that was
already running when the connection ended has an unknown outcome. Recover it
the way a restart does: fetch its late result or withdraw it, never resend a
call that may have run.

A module that was not selected for adoption is drained and stopped by the old
daemon. Its `module.draining` reason is `daemon_shutdown` if its supervised
primary declared `drain-daemon-shutdown/v1` or `drain-daemon-shutdown/v2`,
otherwise `disable`. There is no `accepting: true` and no `module.drain_ready`
wait on this path. Client route notices for that stop still carry `disable`.
If verification rejects a selected child after the switch, the new daemon has
no registered connection to send a drain notice on. A module that misses the
deadline is restarted as before.

The new daemon proves it is serving before it publishes its connection file:
its local socket must be accepting, and it retries an authenticated TCP
probe until the reconnect deadline, so a crowd of reconnecting clients does
not end the resume. If it still fails, or exits for another reason before
publishing, the process exits and the service manager starts a cold daemon.
That daemon finds the attempt's record in the run directory and holds every
carried module process whose pid, start time and executable still match:
it is not signalled, and its module does not start a second copy. The
module's resume HELLO is refused with `RESUME_REFUSED`, so it ends the way a
missed deadline ends it and exits by itself; the module then starts fresh. A
process still running 15 seconds after `reconnect_by_ms` is ended like any
leftover child, and members left in a carried process group keep blocking a
fresh start until they exit. That daemon's `server.describe` reports the
attempt in `counters.last_upgrade` with `outcome: "failed"`,
`stage: "daemon_restarted_cold"` and the held module ids in `held`.

A connection that ends without `module.upgrading` is
still a stop. The Rust and TypeScript SDKs implement this reconnect when the
module declares the capability.
Rust modules can use `ModuleHandler::on_upgrading` to pause local work before
the switch; the SDK waits for it before syncing scopes and calling
`on_reconnected`.

### Local diagnostics

A module that implements the local `doctor` command lists `doctor/v1` in its
manifest's `capabilities.provides`. `ck doctor` reads these declarations from
`catalog.list`. It still tries the command on eligible modules that haven't
declared it and accepts valid reports from them. If the command fails to
produce a valid report, doctor reports a problem only for a module with a
declaration. Otherwise (including when the catalog is unavailable), the module
is listed under “No checks yet”.

### Module lifecycle

- **Drain.** Before a restart, reload or disable, the daemon sends
  `module.draining` with an absolute `deadline_ms`, sends clients
  `route.closing`, refuses new requests with `module_reloading`, and waits up to
  `drain_timeout_ms` (default 30 s) for in-flight requests to finish. It then
  sends `route.closed` to clients and a `GOODBYE` per route and for the module
  itself. An idle module is not kept waiting.
- **Accepting drain.** A module can list `accepting-drain/v1` in the manifest's
  `capabilities.provides`. A daemon supporting it advertises the same token in
  `HELLO_ACK.subc_capabilities`. On an accepting restart or reload,
  `module.draining` includes `accepting: true`: new routes and requests keep
  arriving, but the module should finish long work rather than start more. The
  module must persist any work it accepts before answering and run it after
  restart. Do not opt in if that guarantee cannot be made. When long work is
  done, send `module.drain_ready` on the registered channel-0 connection. The
  daemon also proceeds when `deadline_ms` expires. The deadline is
  `ck module restart --drain-ms` when the operator gives it, else
  `drain_timeout_ms` of the module or the daemon, else 10 minutes. If the daemon
  restarts the module itself because its health checks failed or it rejected its
  configuration, the last of these is 30 seconds. An idle module should send
  `module.drain_ready` at once, so that nobody waits. Tests:
  `accepting_drain_with_no_limit_set_gets_ten_minutes` (`crates/subc-daemon/src/supervise/restart_ordering_tests.rs`),
  `accepting_drain_uses_the_most_specific_limit_that_is_set` (`crates/subc-daemon/src/supervise/restart_ordering_tests.rs`).
  Admission then closes and requests already dispatched have up to five seconds
  to finish. If `accepting` is absent, admission closes immediately as before;
  that includes daemon shutdown, older daemons and `ck module restart --now`.
  A daemon shutdown takes over any accepting drain already in progress.
  When `HELLO_ACK.subc_capabilities` includes `drain-waiting/v1`, the primary
  can also send `module.drain_waiting` on channel 0 during an accepting restart
  or reload. Each report replaces the previous one. Send up to 16 anonymous
  steps, oldest first, and use `more` to count any beyond those 16. The
  `since_ms` of a step is its elapsed time, not a clock reading. `kind` and the
  optional `phase` are open tokens of 1–64 lowercase letters, digits or
  underscores. Use `chat`, `worker`, `consultation`, `side_question`,
  `automation` or `summary`; use `answer` or `tool` for the phase if known.
  Never include a name, title, id or free text. Report state changes at most
  once a second. An empty `waiting` list only means no work can be named:
  send `module.drain_ready` separately when ready. An operator can shorten the
  wait; the module then receives another `module.draining` without `accepting`
  and with the short in-flight deadline.
- **Stop.** A registered module is expected to exit on its own after the
  module `GOODBYE`; the daemon sends it no signal, because a signal would race
  that stop. A `protocol: "none"` module, or a module that has not registered,
  receives `SIGTERM` on macOS and Linux instead. On Windows nothing is sent.
  Whatever is still running when the drain budget ends is killed
  (`request_graceful_stop` in `crates/subc-daemon/src/supervise/drain.rs`). Test:
  `protocol_none_teardown_sigterms_first_and_only_kills_a_child_that_ignores_it` (`crates/subc-core/tests/forwarding.rs`).
  A module registered over the daemon-provided registration channel cannot
  reconnect on that channel, so the Rust SDK ends the process after the daemon's
  module `GOODBYE`: it awaits `ModuleHandler::on_connection_end`, flushes
  replies, then exits, and `serve` never returns. Put shutdown work such as a
  final report or last writes in `on_connection_end`, not after `serve`, and keep
  it to a few seconds. The SDK sets no limit of its own; on daemon shutdown, a
  child still running 29 s after the drain started is signalled.

  When a Linux computer restarts or shuts down, the module has the time logind
  grants (30 seconds on Ubuntu, 5 seconds by default elsewhere), minus the time
  other parts of shutdown need. The ordinary drain and stop limits still apply.
- **Swap.** `supervisor.swap` starts a second process with
  `SUBC_SPAWN_ROLE=swap_candidate` and its own nonce. The candidate registers
  beside the running process but receives no routes until it reports ready
  (manifest `ready`, or `catalog.update`). The daemon then sends new routes to
  the candidate and drains the old process. If the candidate fails or misses
  its ready budget, the old process keeps serving. See
  [`module-readiness-and-swap.md`](module-readiness-and-swap.md).

### A restart the module asks for

A module declares its settings once, at its start. If it learns while it runs
that it would declare something else now, for example because a person installed
an add-on package with its own settings, it asks for a restart. Until then the
settings page doesn't show the new settings.

```rust
if handle.restart_self(RESTART_SELF_DECLARATION_CHANGED).await? {
    // Scheduled. Go on working; the usual drain notice comes when it's time.
}
```

TypeScript: `await provider.restartSelf("declaration_changed")`.

Use `RESTART_SELF_OS_PERMISSION_GRANTED` in Rust or `"os_permission_granted"`
in TypeScript when a person granted a permission that only a new process can
use. On macOS, this can happen with Accessibility, Screen Recording, or Input
Monitoring. Remember across the restart which permission you asked for. Don't
ask again for the same permission unless its state has changed since that
request. If the OS still denies the permission after the restart, tell the
person.

The daemon decides when and restarts the module as a person's `ck module restart`
would. A module with `overlap: "safe"` is swapped instead, so its callers see no
gap. Permission requests allow up to three restarts in ten minutes per module,
apart from the one allowed for declaration changes and other reasons. An older
daemon that supports the operation accepts the permission reason but allows only
one restart in ten minutes for all reasons. A `false` from the client helper
means the daemon doesn't support the operation at all.

Don't exit after asking: an exit that the daemon didn't ask for counts as a
crash. To get rid of a fault, such as a leak or a broken state, exit instead. The
daemon counts it and tells the person when it happens too often.

An in-place upgrade of the daemon restarts a module whose request still waits.
The rules and refusals of the operation are in
[`control-plane.md`](control-plane.md#5-module-requests-to-the-daemon).

## 8. On macOS

Each supervised module, including `protocol: "none"` programs, is launched as
its own responsible process, so privacy prompts (Screen Recording, Files and
Folders, Full Disk Access and others) name the module rather than the daemon.
See [`macos-privacy-identity.md`](macos-privacy-identity.md).

## 9. Testing operator-app routes

For wire tests, build `ck-subc-under-test`, copy it to a filename starting with
`ckdev-` (keep the `.exe` suffix on Windows), and set
`SUBC_TEST_OPERATOR_APP_HARNESS=<name>` in its environment before starting it.
The test daemon logs a warning naming the harness at startup. When a local
`route.open` uses that exact `identity.harness`, the daemon sends an
`alfonso-desktop` `operator_app` stamp in `route.bind` to a target that advertises
`operator-app/v1`. Use a different harness to exercise the unstamped path.

This is a test-build-only facility. The normal `ck-subc` build does not read
the variable, and the test daemon ignores it unless run as a `ckdev-` executable.
