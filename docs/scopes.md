# Scopes: owned identity records in the daemon

This document describes current behaviour. Providers read `scope.describe` and
watch selected epoch endings with `scope.watch`. Sections 2 to 6 define
the record, authority, admission, reader and locking contracts that scope owners, carriers and
providers rely on; section 9 lists the tests that pin them, and section 11 records details the
implementation settled. The daemon advertises `scopes/v1` when these operations are available.

## 1. Why

Several modules act on behalf of a session they did not start: Broca runs a head that
Prefrontal owns, AFT carries that head's GitHub writes to Plexus, and Cerebellum holds grants
"for this conversation". Each needs to know, from something it can trust, which session a route
belongs to, who owns it, and which Fonso (your long-lived AI partner) it acts for. A scope is one record the daemon holds and
stamps on the bind, in place of the self-asserted `session_ref`, `parent_session_ref`, runner
`owner` label and separate delegation registry.

It follows the admission-facts check (`control.rs:2937-2974`) and keeps both of its gates: only
configured principals may set the fields that grant authority, and the daemon stamps the record
without interpreting the rest.

Identity comes from the connection, never the request. `route_open_principal`
(`control.rs:2393`) makes an opener `reserved:<id>` only when its launch nonce matches a live
supervised launch, refuses `bad_consumer_identity` otherwise, and makes it `direct` when it
presents no identity. Every rule below uses that principal.

Scopes prevent accidental identity misuse but do not stop another process running as the same user from taking a module's identity until its launch nonce is delivered over an inherited descriptor and hardened-runtime signing prevents debugger access; see `docs/launch-nonce.md`, §1.

## 2. The record

A scope is identified by `(owner, ref)`:
- `owner`: the principal that registered it, from the registering connection. `direct` cannot
  own a scope.
- `ref`: an opaque string chosen by the owner, unique within that owner only, so no module can
  squat or block another owner's ref.
- `scope_epoch`: an unsigned integer the owner supplies and persists with its own record of
  the session. The owner re-sends the same value for the same session after any restart, its
  own or the daemon's, and uses a higher one when it reuses a ref for a new session. The daemon
  refuses a sync that lowers the epoch of a ref it holds (`scope_epoch_regressed`). Anything
  that must not carry over to a new session (a stored approval, a conversation grant, a frozen
  runner session, a background task) binds to `(owner, ref, scope_epoch)`. Because the owner
  keeps it, it survives daemon restarts and upgrades, which a daemon counter would not.
- `version`: a daemon counter increased when a record's content changes, within one incarnation.
  A sync or apply that re-sends a record unchanged does not move it.
  It is how a bind notices a change between admission and commit (section 4).

Fields:
- `bind_proof_sha256`: optional SHA-256 of the scope's 32 secret bytes, encoded as
  exactly 64 lowercase hexadecimal characters. Accepted in both `scope.sync` and
  `scope.apply`; malformed hashes refuse decoding/validation. The owner mints the
  secret and gives it only to the host that registered the session. Only the
  holder of the scope's bind proof can bind it, in addition to the existing owner,
  carrier and epoch rules. A new epoch replaces the hash and still closes the old
  epoch's routes. The daemon stores only the hash, never the proof.
- `kind`: `head | worker | ephemeral | federated`, fixed for the life of an epoch. A sync that
  changes it at the same epoch refuses that record `scope_kind_changed`; the owner uses a higher
  epoch, which ends the old scope.
- `workdir`: optional absolute session folder (the checkout or worktree root for git).
  The daemon canonicalizes it like a legacy `route.open`'s `project_root`, resolving symlinks
  and allowing a missing tail. Relative or unresolvable paths refuse that record
  as `invalid_workdir`.
- `project_id`: optional opaque ID from the project-registry module (`entorhinal`),
  1–128 printable non-space ASCII bytes (`0x21`–`0x7E`). Malformed ids refuse the
  whole sync or apply as
  `invalid_control_body`. A folder with no registered project needs only `workdir`.
  Both fields are fixed for the epoch: adding, changing or removing either is
  `scope_workdir_changed` or `scope_project_changed`, respectively. Canonical spellings
  of the same folder compare equal. Use a higher epoch to change them.
- `root_key`: optional strict object `{"kind":"remote","key":"owner/repo"}` or
  `{"kind":"label","key":"operator-label"}`. The key is 1–128 printable
  non-space ASCII bytes; unknown kinds and members are refused. It identifies
  the session folder's repository root within its project, distinguishing an
  owned GitHub remote from an operator label even when their text matches.
  Attribution only, fixed for the epoch like `project_id`; the owner fills it
  from its project registry at registration. It requires `project_id`.
  Protocol 0.37.4 adds it to records and stamps: strict record readers require
  the daemon to ship before an owner sends it; older stamp readers ignore it.
- `expires_at_ms`: optional absolute Unix wall-clock milliseconds, fixed for the life of an
  epoch. Omitted means no daemon-enforced expiry. It is a record field, not an attribute;
  any owner may set it, for any kind (see the expiry subsection).
- `parent`: optional `(owner, ref, scope_epoch)` of another scope. The epoch pins the parent
  session. The stamp reports the link as `parent_state`: `linked` (the parent is live at that
  epoch), `pending` (the parent's owner has not synced in this incarnation yet, so the link is
  unverified and grants nothing), or `ended` (the parent's live epoch differs, the parent is gone,
  or the link was refused when verified). A new session under the parent's ref never adopts the old
  session's children or their asks. For billed children, `parent_state` follows the billing chain
  through parents that are themselves billed to a parent: an unresolved ancestor makes the link
  `pending`, and an ended link or changed billing identity makes it `ended`.
- `billed_to_parent`: optional boolean, default false. With `true`, the service takes the billing
  identity from the verified parent instead of the owner supplying it. See [Billing to a parent](#billing-to-a-parent).
- `child_owners`: the principals, other than this scope's owner, allowed to register child scopes
  under it (for example Magic Context's historian under a head). Parenting is a separate right from
  carrying: a carrier gets none by being listed.
- `carriers`: who, other than the owner, may open routes under the scope. Each entry is either
  a bare principal, which may open to any module, or `{principal, targets: [module_id, ...]}`,
  which may open only to the listed modules. Targets are module ids, because `route.open` names
  a target module; the principal half is the principal the opener is stamped as. A targeted
  entry holds 1 to 16 targets; an empty list is refused by name. Bare entries are for runners
  that carry a whole session to arbitrary tools (Broca, `subc-mcp`); every other carrier should
  be targeted. For example AFT on a delegating head is `{principal: "reserved:aft", targets:
  ["plexus", "prefrontal"]}`, and a provider that only files asks with Prefrontal is
  targeted at `prefrontal`. A module whose questions travel back on the route it was called
  on (Cerebellum) is not listed at all. Being a carrier grants nothing on the provider side:
  what a provider does for the session is still decided by the stamp on its own inbound route.
- `attributes`, settable only by the owner, anything else refused by name:
  - `federated` (optional object): paired-peer facts, required only for kind `federated` (below).
  - `agent_id` (string): the head's Fonso, on every head scope that belongs to a Fonso. It is
    identity: the same Fonso id the owner already used when it admitted the session. A head
    scope with no `agent_id` is a chat with no Fonso behind it; prefrontal uses one for a quick
    session, a plain chat in a project folder. Providers treat such a scope as having no Fonso.
    They grant nothing per Fonso on it, and they keep no lasting answer (an "always allow" or a
    standing grant), since no Fonso exists to carry it. The daemon accepts a head scope without
    `agent_id`; only `delegates: true` requires one.
  - `on_behalf_of_agent` (optional string): attribution only, never authority. A provider may
    use it to choose identity-scoped presentation (bot choice, read budgets, bound repositories)
    and for logging. It must never treat it as authority to act as that Fonso, hand out the
    Fonso's per-Fonso handles or consent on its strength, or treat it as `agent_id`.
    Worker scopes can name their head Fonso here without acquiring the head's authority.
  - `delegates` (bool, default false): true lets a provider act as that Fonso. Refused without
    `agent_id`.
  - `flow_id` (optional string): this scope belongs to the named flow (section 2's
    flow identity subsection).
  - `flow_version` (optional unsigned integer), `flow_code_hash` (optional string),
    `flow_install_id` (optional string): the approved installed flow identity,
    present together and only with `flow_id` (see below).
  - `run_id` (optional string): this `ephemeral` scope belongs to one run: a Fonso run with
    `agent_id`, or a worker run with `on_behalf_of_agent` (section 2's Fonso-run identity
    subsection).

**Authority gate.** `agent_id`, `on_behalf_of_agent`, `delegates`, `flow_id`,
`flow_version`, `flow_code_hash`, `flow_install_id` and `run_id` may be set only by
the scope-authority owner, listed in the daemon config key `scope_authority_owners`,
except for the narrow flow authority below. A non-federated scope from any other
owner may carry `kind`, `parent`, `billed_to_parent`, `child_owners`, `carriers`, `expires_at_ms`,
`workdir` and `project_id`, with empty attributes; a sync or apply that sets a
gated attribute from an unlisted owner is refused per record by name
(`scope_attribute_not_permitted`). `expires_at_ms` is not gated by either list.

The daemon config key `flow_scope_authority_owners` (default `["basal"]`) grants a narrower
authority. A module may appear in at most one of that list and `scope_authority_owners`;
config load refuses an overlap with a message naming the module. For a flow-scope owner,
a record that sets any gated attribute must carry `flow_id` and have kind `head` or
`ephemeral`. A `head` record must carry the complete installed identity (`flow_version`,
`flow_code_hash` and `flow_install_id`). An `ephemeral` record must carry `expires_at_ms`;
it need not carry installed identity, but any such fields it does carry obey the usual
all-three rule. The owner may also set `agent_id` and `delegates`; `delegates: true` still
requires `agent_id`. `on_behalf_of_agent` and `run_id` are always refused by name with
`scope_attribute_not_permitted`, as is a gated attribute without `flow_id` or on another
kind. A flow-scope owner's record with no gated attributes behaves exactly like an
unlisted owner's record and does not receive an authorized stamp.

Both authority lists are restart-required: a rescan reports a change but does not apply it.
A change takes effect only on a daemon restart, which closes every route, so no live route
keeps an `owner_authorized` stamp its owner has lost. Providers rely on the stamp's
`owner_authorized` alone and keep no copy of either list (section 7).

### Billing to a parent

Any owner that may set a `parent` link may set `billed_to_parent: true` on the child.
The record must name a parent and cannot supply its own `agent_id`, `on_behalf_of_agent`,
`delegates: true`, `flow_id`, `flow_version`, `flow_code_hash`, `flow_install_id`, `run_id`,
or `project_id`, or have kind `federated` (`scope_attribute_not_permitted`, naming the conflict).
The member grants nothing and does not change
`owner_authorized`, the child's call mode, or the owner, carrier and bind-proof checks.

When the link is `linked`, the stamp's `attributes.on_behalf_of_agent` is the parent's
`agent_id`, otherwise its `on_behalf_of_agent` (including a worker's attribution or its own
derived billing attribution), otherwise absent. `project_id` comes from the parent's scope,
including any derived project. A verified parent can name neither: that is a known, unnamed
billing identity, not a pending link. No authority or other scope fields are inherited.

After the first `linked` result, the agent and project together are fixed for the child's
`(owner, ref)`, not merely its epoch. A re-point to a verified parent with the same identity
at the same child epoch keeps existing routes. A re-point or higher epoch with a different
identity is refused `scope_billing_identity_changed`; use a new ref. The same code refuses
adding the member to a live ordinary ref or removing it from a retained billed ref. A higher
epoch with the same identity is allowed and closes the old epoch as usual. A previously ended
ordinary ref may opt in. If a pending link resolves to a different identity, or a live parent's
identity changes in place, the billed link becomes `ended` instead of adopting the change.

The service remembers billing mode and the first verified identity for every live billed ref
and the latest 10,000 ended billed refs per owner (including omitted and expired refs). It
forgets the earliest ended ref when that cache fills, never refusing a new ref because of the
cache. A service restart also forgets the memory. Runners compare the billing identity against
their own binding before reusing a stored session or grant; a `billed_to_parent` marker without an eligible
matching identity is not a continuation of an earlier unnamed grant.

Owners send `billed_to_parent` only to a service advertising `scope-billed-to-parent/v1` in
HELLO_ACK or `server.describe`. Older daemons reject this unknown record member with
`invalid_control_body` for the whole sync or apply.

### Federated identity

A federated scope represents a program on a paired computer, desktop app, phone or simulator, never a
local Fonso. The daemon setting `federated_scope_owner` names its exclusive reserved module
owner (the pairing module). It is restart-required, like `scope_authority_owners`; rescans
report a change but do not apply it. The owner is not added to `scope_authority_owners`.
Even if an operator lists it there, its federated stamps always have `owner_authorized: false`.

The configured owner may create only federated records; every other owner is forbidden from
creating them or carrying `attributes.federated`. Federated records require that object and
forbid every local identity attribute: `agent_id`, `delegates: true`, `on_behalf_of_agent`,
`run_id`, and all flow fields, plus `workdir` and `project_id`. Violations are per-record `scope_attribute_not_permitted`
in both sync and apply. Parent and `child_owners` links cannot cross the federated owner
boundary in either direction, even while a parent is pending (`scope_parent_not_permitted`).
Carriers are a separate right and may be other modules, but every federated carrier must
list explicit `targets`; an untargeted entry is `scope_carrier_targets_invalid`.

`attributes.federated` is a strict object:

| Member | Type and bounds |
|---|---|
| `peer_class` | `computer`, `app`, `phone`, `sim` or `unknown` |
| `peer_fingerprint` | exactly 32 lowercase hexadecimal characters |
| `peer_box_id` | optional paired computer's stable daemon machine id, exactly 32 lowercase hex, as printed by `ck machine show`; from the pairing roster, absent for phones and simulators |
| `pairing_id` | non-secret opaque token, new for each pairing |
| `peer_name` | 1–80 Unicode scalar values of plain text, no controls or bidi formatting characters; from the local roster, not the peer's hello |
| `origin_principal` | optional sending daemon's route principal: `{"kind":"reserved","module_id":"…"}` with a valid registered module id, or `{"kind":"direct"}`; `unverified` is refused |
| `project` | optional strict object with required `project_id` (portable project key, opaque token) and `root_key` (`{"kind":"remote","key":"owner/repo"}` or `{"kind":"label","key":"operator-label"}`); root keys are 1–128 printable non-space ASCII bytes |
| `remote_claim` | optional strict object, tagged by `kind`, as below |

| Claim kind | Required members | Optional members |
|---|---|---|
| `agent` | `agent_id`: opaque token | `agent_name`: claimed Fonso's display name |
| `worker` | `owner_module_id`: registered module-id syntax; `worker_ref`: exactly 64 lowercase hex | `on_behalf_of`: opaque token, display only; `agent_name`: display name of the Fonso identified by `on_behalf_of`, not the worker |
| `run` | `agent_id`: opaque token | `run_id`: opaque token for the sending run; `agent_name`: claimed Fonso's display name |
| `flow` | `flow_id`, `flow_install_id`: opaque tokens; `flow_version`: integer 1..9007199254740991; `flow_code_hash`: exactly 64 lowercase hex | `agent_id`: owning Fonso's opaque token from the sending flow scope, absent for operator-installed global flows; `flow_name`: flow's display name |

The pairing module carries `origin_principal` from the sending computer's daemon stamp
on the route that opened the call. It sits beside `remote_claim` because a module-to-module
call has no claim; only `reserved` names a launch-verified sending module. A receiving
module must not confuse this remote fact with the local bind's principal. Unlike
`peer_fingerprint`, `peer_box_id` survives a re-key, so receivers comparing residence
records (which computer hosts a resource) use the stable machine id.

The pairing module carries `project` from the sending computer's scope stamp.
Together, `project_id` and the typed `root_key` name a folder portably. A receiving
module resolves the pair through its own project registry; it never uses a path
from another computer. Remote repository names and operator labels remain distinct
even when their key text matches; unknown root-key kinds or members are refused.

Protocol 0.37.4 is a readers-first release: decoders accept these optional fields and `app`
now, but no sender may emit them until every receiver it reaches runs 0.37.4. Older strict
readers reject each addition. Old senders remain valid; absent optional fields are omitted,
not emitted as null. Origin principal, peer machine id, project/root pair, run id and flow owner Fonso id are
identity-bearing, not display metadata.

Opaque tokens use subc's 1–256 printable non-space ASCII byte rule. Module ids use the same
validation as registration: nonempty, at most 255 UTF-8 bytes, not `.` or `..`, no path
separators or controls. Every object refuses unknown members. Invalid identity fields refuse the whole
sync or apply as `invalid_control_body`. Pairing-roster facts (including `peer_name`) and claim
identity fields are fixed for an epoch; changing them is `scope_federated_changed`. Use a higher epoch instead.

Remote `agent_name` and `flow_name` are optional plain text with the same 1–80 Unicode
scalar-value bound and control/bidi exclusions as `peer_name`. Absent names are omitted,
never emitted as null. Receivers drop an invalid name (including a non-string or null) and
keep the claim; a bad display name never refuses the scope or sync. Names are display-only:
never use them in caller identity, mismatch checks, grant keys or consent subjects.
In Rust, use `RemoteClaim::same_identity` to ask whether claims identify the same caller;
ordinary equality still detects display changes. A name may change within an epoch. The
daemon serves the new name without changing the internal scope-version fence used to validate
in-flight binds, or closing routes.

The daemon advertises `scope-federated/v1` in HELLO_ACK and `server.describe`.
Membership in a module's declaration is fixed at HELLO for that connection's lifetime.
`catalog.update` cannot add or remove it (`catalog_update_frozen_capability`), even while a
bind is waiting on target egress. A module changes the declaration by re-registering on a
new connection. Unrelated capability updates are unaffected.
It sends a federated `route.bind` stamp only to a target whose captured manifest declares
that capability. Other targets receive precisely the legacy bind with no scope stamp;
the daemon still tracks owner, ref and epoch, so ending or replacing the scope closes the
route. A `flow` or `run` remote claim never takes that fallback: admission and the captured
endpoint relay re-check refuse `target_federated_unsupported`. This applies on every bind,
including a reconnect after a target loses the capability. Declaring only `call-modes/v1`
does not satisfy the federated contract. Non-federated stamps omit the `federated` member,
preserving the bytes and strict nested decoder compatibility of protocol 0.34.

The federation carrier can create a base scope per pairing and child scopes per remote
claim. A consent carrier entry names the provider's daemon-verified principal and targets
only the consent module. Adding that carrier or target closes no existing route; removing it
closes only its affected routes. The owner ends or re-epochs the base and ends its claim
scopes in the same apply, which closes ordinary, pending and carried routes. The daemon does
not cascade deletion of child scopes.

`workdir` and `project_id` are attribution, never authority. Owners send them after
the daemon advertises `scope-workdir/v1` in `server.describe`. The project-registry
module (`entorhinal`) resolves a folder with
`{"method":"resolve","params":{"canonicalRoot":"<workdir>"}}`. An owner sets
`project_id` only to the `projectId` returned for the same folder, and leaves it
out when the registry has no project for that folder. It never invents an id or
copies one from another session, because every reader groups the session under
that project. The daemon can't check this: it treats the id as opaque and never
calls the project-registry module, which it supervises. A reader that needs
certainty resolves the `workdir` itself. The daemon includes
them in a `route.bind` scope stamp only when the target manifest's
`capabilities.provides` declares `scope-workdir/v1`; other targets receive scope
stamps without those members. Bound scoped routes contribute their workdir to
`supervisor.live_roots` alongside the legacy bind roots. Their activity entries
carry the scope's `workdir` and `project_id`; existing activity fields are unchanged.

Protocol 0.34 identities carry no project fields. For project-free openers,
project attribution comes from the admitted session scope's `workdir` and optional
`project_id`; without those fields there is no project attribution. During
migration, daemon 0.39 also accepts legacy opener project fields and prefers the
canonical opener root over the scope workdir for internal root attribution.

Targets that no longer read project fields from `route.bind.identity` declare
`bind-no-project/v1` in `capabilities.provides`. Daemon 0.39 omits those identity
fields for declaring targets. For targets without `bind-no-project/v1`, it fills
`project_root` from the opener's canonical root, else the admitted stamp's
`workdir` (even when the target does not receive that stamp member), else `/`.
The compatibility fallback is sent as `project_root: "/"`; the daemon does not use
it as an internal project root. A route with neither an opener root nor a scope
workdir has no internal project root.

When the opener supplies a root, its project fields pass through unchanged after
root canonicalization, including an absent `project_id`; adding an id could fork
an existing consumer's session state. For targets without `bind-no-project/v1`
and otherwise identical bind metadata, these opener-root binds preserve the
legacy bytes after canonicalization. Only rootless openers get `project_id` from
the opener, else the stamp, else absent. The independent `scope-workdir/v1` gate
on both stamp members is unchanged; declaring `bind-no-project/v1` does not enable
those stamp members.

`agent_id` and `on_behalf_of_agent` use the Fonso token rule: 1–256 printable, non-space ASCII
bytes (`0x21`–`0x7E`). Malformed tokens refuse the whole sync or apply as `invalid_control_body`.
`on_behalf_of_agent` is mutually exclusive with `agent_id`, `delegates: true` and `flow_id`. Conflicting
combinations refuse that record in sync or apply as `scope_attribute_not_permitted`. It may
accompany `run_id`, which makes the record a *worker run* (see "Fonso-run identity" below).
Adding, changing or removing attribution within
an epoch increases the content version and closes routes with `scope_delegation_changed`.
An unchanged resend does neither.

Owners send this attribute only after the daemon advertises `scope-on-behalf-of/v1` in
HELLO_ACK `subc_capabilities` or `server.describe`. The daemon sends it in `route.bind`
stamps only to targets whose captured manifest provides that same capability, stripping it
for every other target (including one declaring only `call-modes/v1`). Unlike flow or run
identity, removing attribution cannot grant Fonso authority: the scope has no `agent_id`
or delegation. Declaring the capability promises attribution-only handling, not merely
the ability to decode the field. The same capability gate protects describe readers:
only a calling module declaring it receives the attribute (section 5).
The one exception is a worker run's bind: it goes only to a `worker-runs/v1` declarer, which
receives `on_behalf_of_agent` even without `scope-on-behalf-of/v1`, because the attribution
is the run's only identity.

Bounds: at most 10,000 live scopes per owner and 4 KiB of attributes per scope; past either the
sync or apply is refused by name and nothing is applied. Tombstones (section 6) are capped at
1,000 per owner and evicted oldest first; that bound never refuses.

### Personal chats: `personal`

A person can use CortexKit from a chat in their own OpenCode or Pi, with their own sign-in and the app's own
permission rules. No Fonso stands behind such a chat, and CortexKit's spending limits, saved keys and lasting
permissions don't apply to it. `attributes.personal: true` says that a scope belongs to such a chat.
**A stamp without `personal` is always a managed chat**, also when the reader expected a personal one.

- `personal` (optional bool). `true` is the only value; `false` is `invalid_control_body`, so that nobody has to ask what it means.
  It's fixed for the life of an epoch: adding or removing it is `scope_personal_changed`.
- **Who may set it.** Only the owners in the daemon config key `personal_scope_owners` (default
  `["thalamus-harness"]`, restart-required). Everybody else, also an owner in `scope_authority_owners`, is
  refused per record with `scope_attribute_not_permitted`. A module may be in only one of the three lists.
- **What it can't stand beside.** `agent_id`, `on_behalf_of_agent`, `delegates`, `run_id`, every flow field,
  `billed_to_parent`, `child_owners` and kind `federated` are refused the same way. `workdir`, `project_id`, `root_key`,
  `expires_at_ms` and `bind_proof_sha256` are allowed. The kinds are `head` for the chat, `worker` for a subagent
  of the app and `ephemeral` for background work such as a summary.
- **Parent.** A personal scope may have only a personal parent of the same owner, and a scope that isn't personal can't
  have a personal parent. Both are `scope_parent_not_permitted`, while the parent is pending, too. So no other module gets a scope that looks
  personal: work of its own for such a chat runs in a managed scope, with its limits, or through the owner.
  If a pending link proves incompatible when the parent owner first syncs, the parent is accepted and the child's link ends, draining its routes with `scope_parent_ended`.
- **Carriers** need explicit `targets`, as in a federated scope.
- **Targets.** A route under a personal scope opens only to a module whose manifest provides `scope-personal/v1`.
  Any other target is refused `target_personal_unsupported`, not retryable. `scope.describe` refuses a reader without it as
  `scope_personal_unsupported`. By declaring it a module says that it knows the rules in section 7.

The daemon advertises `scope-personal/v1` in HELLO_ACK and `server.describe`. An owner sends the attribute only then: an
older daemon refuses the record.

**The app's connection.** A command that a Fonso runs is a program of the same user and could connect as if it were the
person's app. So before the owner accepts such a chat, it reads the bind's peer fact `confined`
(see [`module-surface.md`](module-surface.md#4-routes-routebind)) and accepts only `"no"`.

### Expiry: `expires_at_ms`

The daemon ends a live scope when its absolute deadline is at or before the current wall clock.
Expiry has the same effects as omission from a full sync: the ref@epoch is tombstoned, its
routes close with `scope_ended`, and its children stay live with `parent_state: ended` and
their routes drain with `scope_parent_ended`. There is no new close reason. Each expiry logs a warning with
the owner, ref, epoch, deadline and number of routes closed.

A new epoch's deadline must be in the future and at most `MAX_SCOPE_EXPIRY_AHEAD_MS`
(86,400,000 ms, 24 hours) ahead. A passed deadline is refused per record as `scope_expired`;
a deadline more than 24 hours ahead, including `u64::MAX`, is `scope_expiry_too_far`.
Changing, adding or removing the deadline on a live epoch is `scope_expiry_immutable`,
even if the proposed value is past or beyond that horizon; the stored value stays unchanged.
An unchanged deadline is not re-checked against the horizon. To end early, omit the scope
from a full sync or name its ref@epoch in `scope.apply`'s `end`. To use a different deadline,
register a higher epoch; there is no shortening or extension within an epoch.

The evaluation points are:
- **Periodic sweep:** while any live scope has a deadline, the daemon sweeps at most 1 s
  apart. It judges by Unix wall time, not monotonic elapsed time; a deadline passed during
  sleep is ended at the first sweep after wake, at most 1 s later. The sweep works even
  after the authority connection closes and changes neither authority nor `last_generation`.
- **Accepted `scope.sync` or `scope.apply`:** under the scope write lock, the daemon sweeps
  only the calling owner's expired scopes before classifying entries. Every whole-call
  check must pass, including the resulting live-count limit; a whole-call refusal commits
  nothing, including no sweep. A scope ended by this call's sweep appears once in its
  `ended` reply. Re-sending that epoch is `scope_expired`, explicitly ending it is
  `not_live`, and a higher-epoch upsert is `created`, not `replaced`. A per-record refusal
  does not undo an accepted call's sweep.
- **`route.open` admission:** after finding the live epoch and before checking the carrier,
  a passed deadline refuses the open as `scope_not_live`, naming the ref and passed deadline.
  Admission does not mutate the table, and `scope_expired` is not a route-open code.
- **Request admission on an open route:** at or after the scope's deadline, the daemon
  refuses new requests with `unknown_channel`, just as after a sweep has closed the route.
  The refusal prompts an immediate expiry sweep for normal route closure. Requests already
  admitted are not subject to the deadline check.

`scope.describe` evaluates the deadline against wall time, as admission does: at or after it,
describe reports the scope `ended` with its epoch and no stamp, even before a sweep has
moved it to the tombstones. Before the deadline it returns `expires_at_ms` in the live stamp; the bind stamp carries that deadline only
to a target declaring `call-modes/v1` (section 4a). The deadline is fixed per epoch, so the
bind-time value stays exact. A `scope.watch` on the epoch receives `ended` after
a sweep expires it. Without a watch the owner learns through describe,
`scope_expired`, or `ended` in a call whose own sweep ended the scope.
A periodic or request-triggered sweep's ends do not appear in a later
call's `ended` reply.

Expiry tombstones retain their cause: re-sending that ref@epoch, even without a deadline,
is `scope_expired` while the tombstone is held. Omission, an explicit end or replacement
before the deadline creates an owner-ended tombstone and yields `scope_epoch_ended` instead.
Tombstones are in-memory and share the 1,000-per-owner oldest-first bound. A restart or
eviction can lose them, but a fresh store still refuses a passed deadline. Owners must
therefore re-send each record with its original deadline; an absent or future deadline
can be accepted after tombstone loss. Moving wall time backwards delays a not-yet-ended
scope but never revives an ended one while its tombstone is held.

### Flow identity: `flow_id`

The optional `attributes.flow_id` means "this scope belongs to flow X". An owner in
`scope_authority_owners` may set it; an owner in `flow_scope_authority_owners` may set it
under the narrow head/ephemeral rules in section 2's authority gate. Any unlisted owner
receives `scope_attribute_not_permitted`, just as for `agent_id`. The daemon stamps it
verbatim in `ScopeStamp.attributes` on
`route.bind`. Providers use it to distinguish a flow's routes from a head's,
and treat a non-owner opener on a flow scope as the flow's carrier.

It is 1–256 printable non-space ASCII bytes, checked with the shared opaque-token
validator. A malformed value refuses the whole sync or apply as `invalid_control_body`, naming
`flow_id`. Scope refs retain their existing acceptance rule. For a full authority owner,
`flow_id` alone, without `agent_id` and with `delegates: false`, is valid; a narrow
flow-scope owner must satisfy the head/ephemeral identity rules above. `delegates` still
requires `agent_id`.

The bind stamp's flow identity is fixed for that route. As with `agent_id`, a
same-epoch change (including adding or removing `flow_id`) is accepted, bumps the
scope's content version, and drains every route under it with
`scope_delegation_changed`. New binds carry the new value; an unchanged re-sync
neither bumps the version nor drains routes.

An installed, approved version can additionally carry these optional attributes:

| Field | Grammar |
|---|---|
| `flow_version` | unsigned integer from 1 through 9007199254740991 (2^53 − 1) |
| `flow_code_hash` | exactly 64 lowercase hexadecimal characters: SHA-256 of the approved code |
| `flow_install_id` | shared opaque token: 1–256 printable non-space ASCII bytes (`0x21`–`0x7E`), like `flow_id` |

All three must be present together or all absent, and require `flow_id`. When
registering an identity, a partial set or any installed identity without `flow_id` refuses that record as
`scope_attribute_not_permitted`, naming the fields, just like other invalid
attribute combinations. Malformed individual values refuse the whole sync or
apply as `invalid_control_body`, naming the field. Only a full or narrow flow-scope
authority owner may set them, subject to the head/ephemeral rules above; a carrier cannot
assert its own approved identity.

Unlike `flow_id` alone, the installed identity is immutable within an epoch.
Adding, changing or removing any of the three fields refuses the record as
`scope_flow_identity_changed` and leaves the live record and routes unchanged.
This immutability refusal also applies when a change would leave a partial set.
Re-sending the same values is idempotent. A new installed version needs a new
scope or a higher epoch; replacing an epoch closes its old routes as usual. A
provider that grants something to one installed version of a flow, such as a
secret, should key the grant on these daemon-stamped fields, never on a
version the carrier reports in a request.

The daemon includes these three fields in `route.bind` only when the captured
target manifest's `capabilities.provides` declares `flow-identity-scopes/v1`, and
in `scope.describe` only when the calling module provides the same capability.
Otherwise it strips all three, preserving the legacy stamp bytes. This reader
capability does not replace `flow-scopes/v1` or `call-modes/v1` admission, and
neither of those older capabilities implies installed-identity reader support.

### Operations served to flows: `flow_operations`

`flow-scopes/v1` and `call-modes/v1` admit flows module-wide, but a module may serve
only some of its management operations to a flow-scoped call and refuse the rest. It
says which with the optional manifest list `flow_operations`, a list of its own
management operation names:

- **Present:** the module serves a flow-scoped call only for the listed operations.
- **Empty list:** the module admits no operation under a flow scope.
- **Absent:** the module has not said. A reader, such as an install check deciding
  whether a flow can run against its targets, treats absence as unknown and falls
  back to the module-wide capability. Absence never means "none".

The list is meaningful only when the manifest provides `flow-scopes/v1` or
`call-modes/v1` in `capabilities.provides`. At HELLO the daemon drops the whole list,
with one WARN naming the reason, when the manifest declares neither capability, when
a name is not a management operation of the same manifest, when a name repeats, when
the list holds more than 256 names, or when it is not an array of strings. The module
still registers, as if it had not declared a list.

The daemon relays a valid list unchanged through `catalog.list` and never enforces
it: it does not read request bodies. Each module refuses the operations it does not
admit under a flow scope itself. The field is omitted when absent, so manifests and
catalog entries without it keep their bytes, and older daemons ignore it.

### Fonso-run identity: `run_id`

The optional `attributes.run_id` identifies one run; run scopes use the existing `ephemeral`
kind, not a new kind. A record with `run_id` carries exactly one of:
- `agent_id`: an *Fonso run*, which works for and as that Fonso under the rules below;
- `on_behalf_of_agent` and no `agent_id`: a *worker run*, which works for that Fonso without
  its authority. Masons and sidekicks run codemode under worker scopes, and a worker scope
  never carries `agent_id`: giving the run one would hand the worker its head's authority.
  A worker run keeps every other refusal: `delegates` needs `agent_id` and `on_behalf_of_agent`
  cannot accompany `delegates` (`scope_attribute_not_permitted`), and `run_id` cannot
  accompany `flow_id`. Record validation does not check the parent's kind: a worker run is
  attribution-only whatever its parent is, and the parent may not be linked yet.

Like `flow_id`, `run_id` is 1–256 printable non-space
ASCII bytes. A malformed token refuses the whole sync or apply as `invalid_control_body`,
naming `run_id`. Only an owner in `scope_authority_owners` may set it; an unlisted owner gets
`scope_attribute_not_permitted` even when the scope has a permitted expiry.

After the existing delegates-without-Fonso check, the daemon refuses a record with:
- `run_id` with both `agent_id` and `on_behalf_of_agent`: `scope_attribute_not_permitted`
  (checked first, with the other attribution conflicts);
- `run_id` with neither `agent_id` nor `on_behalf_of_agent`: `scope_run_id_without_agent`;
- both `run_id` and `flow_id`: `scope_run_id_with_flow_id`.

A run record may set `delegates: true`; the run-authority rule is enforced at route admission
and relay re-check instead of record validation. A delegating run binds only to a module
declaring `call-modes/v1`. A non-delegating run may also bind to a legacy
`agent-run-scopes/v1` target, which was written assuming a run never carries its Fonso's
authority (sections 4 and 4a). `scope_run_id_delegates` remains a stable code for older peers,
but this daemon's record validation no longer emits it. The daemon stamps `run_id` verbatim
in `ScopeStamp.attributes` on admitted binds. Changing, adding or removing it on a live
epoch is accepted, bumps `version` and drains every route under the scope with
`scope_delegation_changed`. An unchanged resend does neither. A scope with only `flow_id`
retains its existing flow rules and capability gate.

**Hook routes need none of these capabilities.** A route that selects the role
`step-transform-provider` at `v2` and no other role, to a module that provides
`step-transform-provider/v2`, is admitted under every run scope, also under a delegating one or a
worker run's. The capabilities protect a module that acts for a Fonso and could take a
program's call for the Fonso's own. On a hook route the module acts for nobody: it judges a call
that another module carries out, and its contract
(`cortexkit-role-step-transform-provider`) says that a module which runs programs asks it about
their calls, too. The bind has `run_id` in its stamp, and the other fields only as far as the
module's capabilities allow, as on every route. A route that selects a further role can carry
tool calls and keeps the requirements below, and so does `route.authorize`, which answers for
stored tool calls.

A worker run binds only to a module declaring `worker-runs/v1`, never to one declaring only
`call-modes/v1` or `agent-run-scopes/v1`: both were written assuming a run carries its Fonso's
identity (section 4b). The daemon advertises `worker-runs/v1` in HELLO_ACK `subc_capabilities`
and `server.describe`. Rollout is readers first: the daemon ships first; providers declare
`worker-runs/v1` only after checking their codemode path treats a run without `agent_id` as
attribution only; and only then does the owner (core) register worker runs, and only with a
daemon advertising the capability, since an older daemon refuses the record.

## 3. Registering: `scope.sync` and `scope.apply`

An owner sends its full set: `scope.sync {generation, scopes: [...]}`. Once an accepted full
sync has made this connection the authority, it may send a delta instead:
`scope.apply {generation, upsert: [ScopeRecord, ...], end: [{ref, scope_epoch}, ...]}`.
Apply changes only the named refs, uses the full sync's per-record checks, and shares its
generation sequence. It never takes authority or resets the generation baseline; a connection
that would need to take authority must first send a full sync, or gets `scope_sync_required`.
An owner with a large set can register or end one scope without re-sending thousands.

**One sync authority per owner.** Each owner has exactly one connection whose syncs are
accepted: its authority. The first connection of an owner to sync becomes the authority. A
sync from any other connection of the same owner is refused `scope_sync_not_authority`, with one
exception: a connection presenting the owner's current launch nonce takes authority from one
presenting an older launch's nonce. "Current" is the supervisor's active launch for that module
id, the one whose nonce it records as the module's spawn nonce, never merely the newest spawn: a
blue/green candidate is recorded as the swap's candidate token until promotion, so it is not
current and cannot take authority, and a candidate that fails and is rolled back never had it. So
a restarted owner process is never locked out by its predecessor's connection that is wedged but
still open. That
covers a blue/green swap, where the owner briefly has two connections: the candidate is refused
until cutover. Promotion changes no scope-table authority or set: the promoted connection's
first accepted full sync takes authority. An apply from it before that sync is
`scope_sync_required`; the superseded connection is refused `scope_sync_not_authority`.
When the authority connection closes, authority is free, and the next accepted full sync
from that owner takes it, never an apply.

**Generations.** A sync or apply from the authority must carry a generation larger than the last
accepted; an equal or smaller one is `scope_sync_stale`, and a whole-call refusal changes nothing.
The first sync from a connection that has just taken authority is a full replace at any generation,
and its generation becomes the new baseline. So a restarted owner, or an owner after a daemon
restart, is never locked out, and a stale connection can never overwrite a newer one.

**Effect of a sync.**
- An accepted call first sweeps the calling owner's expired scopes (section 2); it does not
  sweep another owner's scopes.
- A scope present before and absent now is ended: tombstoned, and every route under it drained
  with reason `scope_ended`.
- **An ended scope cannot come back.** Within an incarnation, a record naming a tombstoned
  `(owner, ref, scope_epoch)` is refused `scope_epoch_ended`, or `scope_expired` if expiry ended
  it; the owner must use a higher epoch.
  Across a daemon restart the tombstones are gone, so owners persist a removal, with its epoch,
  before syncing it away, and never re-send a removed epoch.
- A stamp is a snapshot taken at bind, so revoking authority ends the routes that carry the old
  stamp, each with its own reason so a carrier can tell them apart:
  - `scope_carrier_removed`: the opener is no longer a listed carrier, or the route's target is
    no longer in its entry's `targets` (widening a list changes nothing live);
  - `scope_delegation_changed`: `delegates` changed in either direction, or `agent_id`, `on_behalf_of_agent`, any flow identity field, `run_id`, the scope kind or `owner_authorized` changed;
  - `scope_ended`: the scope is gone, expired, or replaced by a higher epoch.
  - `scope_parent_ended`: the scope's parent ended (section 3).
  These are new `route.closed` reasons. Older SDKs map an unknown close reason to "do not
  reopen", which is right for the first and third; only carriers that use scopes, which are new
  code, receive any of them.
- A sync that gives a live `(owner, ref)` a higher `scope_epoch` ends the old scope (tombstone,
  drain with `scope_ended`) and creates the new one. A new session never inherits a live route,
  stamp or approval of the old one.
- `parent` is checked against the parent's owner's synced set. When that owner has synced in this
  incarnation, the edge is accepted only if the syncing owner is the parent's owner or is listed in
  the parent's `child_owners` and the named epoch is the parent's live one; otherwise the record is
  refused `scope_parent_not_permitted`. When the parent's owner has not synced yet, which happens
  when owners re-sync in any order after a daemon restart, the child is accepted with
  `parent_state: pending` and the edge is checked when the parent's owner syncs: it becomes
  `linked` if it passes, or `ended` if the parent is absent, at another epoch, or the edge is not
  permitted. A child is never refused, and nothing bound to it deleted, only because the parent's
  owner synced later. A cycle is refused.
- When a parent ends, its children stay and their state becomes `parent_state: ended`. That
  change drains the children's live routes with reason `scope_parent_ended`, so no live route keeps
  a stamp saying the parent is live; a carrier re-opens and gets the current stamp. The change
  from `pending` to `linked` drains nothing. One owner's removal never tears down another owner's
  routes.
- `scope.sync` from `direct` is refused by name.
- **A refused record does not block the rest.** A record refused on its own merits (for example
  `scope_epoch_regressed`, a forged parent, a gated attribute) keeps its post-sweep state and is
  named in the reply with its reason, and the other records apply. An expiry sweep committed by
  the accepted call is not undone by a record refusal. The generation rule still
  applies to the sync as a whole: a stale generation refuses everything and changes nothing.

### Applying a delta

`scope.apply` is a module control request on the owner's registered module connection, just
like sync. Whole-call refusals are error frames; they change neither the set nor generation
and run no sweep. Checks run in this order:
1. No module registration: `not_registered`.
2. The connection fails the launch-nonce authority check: `scope_sync_not_authority`.
3. It is not already the authority through an accepted full sync: `scope_sync_required`.
4. `generation <= last_generation`: `scope_sync_stale`.
5. An empty ref, a duplicate in either list, a ref in both lists, or a malformed `run_id`
   or `flow_id`: `invalid_control_body`, naming the ref or field. More than 10,000 entries
   in either list is `scope_live_limit_exceeded`; an upsert with more than 4 KiB of
   attributes is `scope_attributes_too_large`.

Otherwise the calling owner's expiry sweep and per-record upserts are evaluated together
with the named ends. An upsert yields `created`, `replaced`, `updated`, `unchanged` or
`refused`, with the same codes as sync. An end removes only the exact live ref@epoch; its
outcome is `ended`. Any other end, including a ref the sweep just ended, is `not_live`,
not an error. Unnamed scopes stay live. Parent-link and cycle checks use the post-apply set:
held scopes after the sweep, minus matching ends, plus accepted upserts.

If that resulting set exceeds 10,000 live scopes, the entire call is
`scope_live_limit_exceeded`, with nothing committed, including the sweep. At the cap, one
matching end plus one new upsert succeeds; so does one new upsert when an expired held scope
frees a slot. An explicit end has every effect omission has: `scope_ended` route drains,
child links becoming `ended`, and tag publication. Children remain live.

The reply is `{generation, results, end_results, ended}`. `results` contains a
`ScopeRecordResult` for each upsert in request order; `end_results` contains
`{ref, scope_epoch, outcome}` for each end in request order. `ended` lists every scope the
call ended, each ref at most once, including swept scopes and replaced epochs but not their
children. An accepted call advances generation even if every upsert is refused, every end
is `not_live`, or both lists are empty. A later full sync still ends every scope it omits.

HELLO_ACK advertises `scope.apply` in `subc_ops`. That op also signals support for
`expires_at_ms`; older daemons reject that record field. `ModuleHandle::scope_apply` returns
`ScopeCallError::NotSupported { op: "scope.apply" }` without sending anything when the op
is absent. Whole-call error frames become `ScopeCallError::Refused`; per-entry refusals and
`not_live` stay in the reply. An unexpected reply variant is `ScopeCallError::Protocol`.

## 4. Opening a route under a scope

`route.open` accepts `scope: {owner, ref, scope_epoch, bind_proof?, hold_presence?}`. `bind_proof` is
base64url of the 32 secret bytes without padding. The daemon decodes the proof,
hashes those bytes with SHA-256 and compares digest bytes in constant time, at
admission and again before sending the captured relay bind, but only when the
opener's daemon-stamped principal is not `reserved`. Reserved modules, including
the owner and listed reserved carriers, are attested by their launch nonce and
need no proof; any proof they send is ignored. Direct and other non-reserved
openers must present a matching proof under a hashed scope. A record without a hash
behaves exactly as before: a selector's proof, even malformed, is ignored. Hosts
may therefore send proofs unconditionally once they hold one. Proofs never enter
logs, refusal detail, `scope.describe`, module `route.bind` stamps or activity
attribution; the hash also stays out of describe replies and bind stamps.
Scope owners should set `bind_proof_sha256` only when the daemon they are
connected to advertises `scope-bind-proof/v2` in HELLO_ACK or `server.describe`.
The daemon also advertises v1 for compatibility; v1 alone does not promise the
reserved-opener exemption. Older daemons may reject records carrying the hash.

A scope that bills to its parent can bind only while its effective parent link is `linked`.
The daemon reads the link, derived billing identity and scope tag together. It refuses
`scope_parent_pending` (retryable) or `scope_parent_ended` (terminal) before relaying a bind;
a parent ending during an open also changes the tag, so an earlier admission cannot commit.
The bind carries `billed_to_parent: true` only if the target provides `scope-billed-to-parent/v1`.
The derived `attributes.on_behalf_of_agent` and `project_id` use the existing bind gates,
`scope-on-behalf-of/v1` and `scope-workdir/v1`, respectively. A child without this member
continues to admit binds even when its `parent_state` is `ended`.

### Idle-only rotation and connection-held presence

An owner may set `replace_only_if_idle: true` on a record in `scope.sync` or
`scope.apply` to rotate its epoch or change its bind-proof hash without taking
over a live session. If the ref is live and the proposed record has a higher
epoch or changes `bind_proof_sha256` at the same epoch, the daemon refuses that
record while the current epoch has any non-reserved opener's bound route,
admitted bind still in flight, or connected presence holder. Reserved openers'
routes do not show whether the host is alive and do not count. The per-record result is `outcome:
"refused"`, `code: "scope_epoch_in_use"`; its message says routes are still bound
without counting or naming them. The old record and routes stay untouched;
other records apply independently. Created and unchanged records are never
refused by this condition. The flag is a request condition, not stored scope
content; absent or false preserves unconditional replacement and its usual
route drains.

Admission of non-reserved openers reserves epoch usage under the same scope-table write lock that
checks and applies conditional records. The reservation remains counted while
egress is waiting, while the module handles the bind, and after commit until
route closure. Failed or cancelled binds release it. No open can enter between
the idle check and the change; ordinary tag/proof rechecks still settle binds
against unconditional updates.

A host can send `hold_presence: true` in its selector to keep its client
connection present for that scope epoch after a successful admitted bind.
In-flight binds already block rotation; refused opens create no lasting
presence. Presence survives route closure, including a target module restart,
so another local process cannot take over during the host's rebind window.
Closing the holder's connection removes presence. Replacing, ending or
expiring the epoch discards its holders; a daemon restart clears all in-memory
state and all connections. Presence is capped at eight distinct connections
per epoch (including provisional holders during binds); additional opens still
bind but do not add presence. Repeated opens on a holder's connection share its
entry. A reserved opener's `hold_presence` records no presence, even after a
successful bind.

Both fields require `scope-replace-if-idle/v1`, advertised in HELLO_ACK and
`server.describe`. Owners send the condition and hosts send `hold_presence`
only after seeing that capability: older daemons reject unknown record and
selector fields. `scope_epoch_in_use` is terminal, not an automatic retry
instruction; the owner decides when to attempt registration again.

Every opener sends `scope_epoch`, the owner
included: an owner forwarding a call names the epoch of the call it serves, so an old inbound call
can never be carried into a newer session that reused the ref. The daemon admits the open only
when the opener is the owner or a listed carrier, and otherwise refuses by name (the full set is
in section 5a):
- `scope_epoch_required`: the open named no epoch. Terminal.
- `scope_bind_proof_required`: a non-reserved opener's record has a hash but its selector has no proof. Terminal.
- `scope_bind_proof_mismatch`: a non-reserved opener's proof is not valid unpadded base64url of 32 bytes,
  or its SHA-256 differs from the record's hash. Terminal; clients never retry it.
- `scope_not_synced`: the owner has not synced since this incarnation started and is configured.
  Retryable: after a daemon restart a carrier's open can arrive before the owner re-syncs, and
  the carrier waits within its own bound.
- `scope_not_live`: the owner has synced and the ref is not in its set, or the owner is not a
  configured module, or the live epoch's deadline has passed. Terminal. A deadline refusal
  names the ref and deadline and does not mutate the table.
- `scope_ended`: the named `scope_epoch` does not match the live record. Terminal.
- `scope_not_carrier`: the opener is neither the owner nor a listed carrier, or it is a targeted
  carrier and the target module is not in its list. Terminal.
- `target_flow_unsupported`: the scope carries `flow_id`, but the target's
  registered manifest provides neither `call-modes/v1` nor `flow-scopes/v1` in
  `capabilities.provides`. Terminal. Declaring either capability promises that the module
  recognises the field and applies flow behaviour: it never treats a flow as its owner Fonso
  for approvals, writes or grants. A protocol-version declaration alone does not
  make that promise. The refusal names the target and the capability; nothing
  is sent to the module and no bind is relayed. Never remove `flow_id` to
  accommodate an unsupported target: that would make the flow look like its
  owner's ordinary session. Scopes without `flow_id` and unscoped routes keep
  their existing admission.
- `target_agent_run_unsupported`: the scope carries `run_id`, but the target's registered
  manifest provides neither `call-modes/v1` nor `agent-run-scopes/v1` in
  `capabilities.provides`, or the run delegates and the target does not provide
  `call-modes/v1`, or the scope is a worker run (`run_id` without `agent_id`) and the target
  does not provide `worker-runs/v1`. Terminal; the message names the target and capability
  requirement, including delegation or `worker-runs/v1` when that is the reason, and no bind
  is relayed. A hook route is exempt (section 2). Never drop `run_id`
  to bypass the gate. Scopes without `run_id` and unscoped routes do not require the run gate.

Both gates run at admission and again against the connection captured for relay; a failed
re-check releases the reservation. The captured endpoint also determines which new bind
fields can be emitted, even if the earlier lookup by module id found a different manifest.

There is no relay class: a module that must present a scope onward is listed as a carrier. A carrier
route lives until the carrier closes it or the scope ends or changes as in section 3.

On admission the daemon captures `(scope_epoch, version)` into the pending bind and stamps the
bind with `scope {owner, ref, scope_epoch, kind, parent, parent_state, attributes}`, next to the
principal it already stamps. The immediate opener stays in the principal field. The stamp also
carries `owner_authorized`, computed by the daemon: true when the owner is listed in
`scope_authority_owners`, or when a `flow_scope_authority_owners` owner's record passed the
narrow flow-scope checks. On that narrow stamp, true vouches for `flow_id`, the complete
installed identity when present, and any author `agent_id` and delegation the record carries.
Delegation retains its usual meaning and still requires `agent_id`; `on_behalf_of_agent` and
`run_id` can never be present on the strength of this narrow authority. A flow-scope owner's
record with no gated attributes has `owner_authorized: false`. Providers check the flag rather
than keeping their own copy of either list.

The stamp includes `attributes.run_id` when set, and `expires_at_ms` when set and the
captured target declares `call-modes/v1`. Run and flow binds are capability-gated;
`attributes.on_behalf_of_agent` is included only for `scope-on-behalf-of/v1` targets;
`scope.describe` returns the attribution field only to calling modules declaring that
capability; other attributes and the deadline keep their existing behavior.
A worker-run bind, which reaches only a `worker-runs/v1` declarer, also carries
`expires_at_ms` and `attributes.on_behalf_of_agent` without either of those capabilities.

**Commit.** When the module acks the bind, the daemon checks the captured `(scope_epoch,
version)` against the current record before the route becomes routable. If the scope ended or
changed, the open is refused as `scope_ended` (terminal) or `scope_changed` (retryable: nothing
was sent, and the caller re-opens against the current record). That refusal is a settled
rejection, handled beside the existing superseded-endpoint arm in `complete_pending_relay`: it
releases the reserved route pair, sends the module a channel-scoped GOODBYE for the binding it
just created, and answers the waiting `route.open` with the named refusal. It is never an `Err`
from `commit_route_locked`, which would close the module's whole connection and every other
client's routes to it.

A provider must not take irreversible action inside `on_bind`: the route is not live until
commit, and commit can still refuse it.

## 4a. Call modes

`route.bind.call_mode` is an optional field beside `scope`, stamped by the daemon, never
claimed by the caller. It is `codemode` for a scope carrying `attributes.run_id`, `flow` for
one carrying `attributes.flow_id`, and `classic` for a plain scope or no scope. The shared
`derive_call_mode` function supplies this rule to both the daemon and the Rust SDK.

A target whose captured relay endpoint declares `call-modes/v1` (a *declarer*) receives
`call_mode` on every bind, including classic binds. Declaring the capability promises to
read the mode on every bind and handle all three known values. A provider must refuse an
unknown mode; the wire enum preserves unknown strings as `CallMode::Unknown` rather than
failing decoding.
A target declaring `worker-runs/v1` also receives `call_mode: codemode` on a worker-run bind,
whether or not it declares `call-modes/v1`.
No other target receives `call_mode` or the stamp's `expires_at_ms`, because a reader that
predates a field may reject it and stop serving. Field selection uses the captured endpoint,
not the admission lookup by module id.

During migration, a non-delegating run binds to a target declaring either `call-modes/v1`
or `agent-run-scopes/v1`, and a flow binds to either `call-modes/v1` or `flow-scopes/v1`.
A legacy target still receives the existing scope attributes, but neither new bind field,
even when the scope has a deadline. A target declaring neither matching capability is
refused. A delegating run record is accepted, but its route binds only to `call-modes/v1`:
the run-authority rule has moved from record validation to admission and relay re-check.
The legacy capabilities remain supported in this release and retire only after a fleet
census in a later release.

For an older daemon that admits a dual-declaring provider through its legacy capability
and omits `call_mode`, the Rust and TypeScript SDKs derive `RouteBindRequest.call_mode` from the bind's
scope: codemode for a run, flow for a flow, classic otherwise. A missing field is not a
blanket classic default. A daemon that predates call modes rejects `run_id` together with
`delegates: true` during record validation, so it never sends a delegating run bind.

Mode is separate from the caller's role, selected by core as the tool-call `preset` and
unchanged by this release. Providers enforce each tool's permitted modes and refuse
unsupported combinations: the daemon never reads data-plane request bodies or tool names, so it
cannot enforce per-tool modes. The providers' design lives in
prefrontal's docs/designs/call-modes.md.

## 4b. Codemode runs

A codemode run is one program that a carrier module runs for one Fonso, calling tools for that
Fonso until the program finishes. Each run has its own scope, a *run scope*: a scope carrying
`attributes.run_id`, on which every bind to a `call-modes/v1` provider is stamped
`call_mode: codemode` (section 4a). This section is the contract for providers that serve
those calls.

A run is either an *Fonso run*, started by a head and carrying the head's `agent_id`, or a
*worker run*, started by a worker (a mason or sidekick) and carrying only
`on_behalf_of_agent`, which names the head the worker serves without granting its authority
(section 2). Unless a paragraph says otherwise, this section describes Fonso runs; worker runs
have their own paragraph below.

**Who does what.**
- The run's owner, a module listed in `scope_authority_owners`, registers and ends run scopes.
  Only such an owner may set `agent_id` and `run_id` (section 2). A carrier asks the owner for a
  run under its own module identity, never the Fonso's, and the owner decides whether the Fonso
  may have one.
- The carrier opens one route per provider on the run scope and calls tools on those routes. It
  never widens the scope and never calls a provider the run does not include.
- The daemon admits only the owner and listed carriers, stamps every bind and drains routes as
  section 5a says. It never reads tool names or request bodies, so it cannot police which tools
  a run calls.
- The provider decides each call from its route's bind stamp alone.

**The record.** A run scope is an ordinary scope record. The daemon enforces the attribute rules
of section 2; the rest is how the owner registers a run:
- `kind: ephemeral`;
- `attributes.agent_id`, the Fonso the run acts for, and `attributes.run_id`, the run. A
  `run_id` needs exactly one of `agent_id` or `on_behalf_of_agent` and cannot sit beside a
  `flow_id`;
- `carriers`: the carrier module alone, targeted at the run's providers and the module that
  serves its model calls. A targeted entry lists at most 16 modules;
- `parent`: for attribution only; it grants nothing. A Fonso run's parent is the scope of the
  head that started it, and a head scope always carries `attributes.agent_id`. A worker run's
  parent is the worker's task scope, which carries no `agent_id`. The daemon does not check
  the parent's kind;
- `expires_at_ms`: the run's deadline, fixed for the epoch and at most 24 hours ahead;
- `delegates`: either value is accepted. A delegating run binds only to providers declaring
  `call-modes/v1`, which act as the Fonso only under the checks in section 7.

**Worker runs.** A worker run is registered like a Fonso run, with these differences:
`attributes.on_behalf_of_agent` instead of `agent_id`, never `delegates`, and the worker's task
scope as `parent`. Its routes bind only to providers declaring `worker-runs/v1`; every other
target, including one declaring only `call-modes/v1` or the legacy `agent-run-scopes/v1`, is
refused `target_agent_run_unsupported` at admission and relay re-check. Declaring
`worker-runs/v1` promises that the provider handles a codemode bind with `run_id` and no
`agent_id` as attribution only: it never acts as, consents for, or hands out per-Fonso handles
of the attributed Fonso, and it does not look up the Fonso's own access through the parent
link (obligation 3 below applies only to Fonso runs). A declarer receives `call_mode:
codemode` and the stamp's `on_behalf_of_agent` even without `scope-on-behalf-of/v1`, since the
attribution is the run's only identity. Lifetime, re-checks and drains are those of any run.
Rollout is readers first: daemon, then providers declaring `worker-runs/v1`, then the owner
emitting worker runs (section 2).

**Which tools a run may call.** A provider serves codemode runs by declaring `call-modes/v1`
and listing `codemode` in the catalog `modes` of each tool that serves them. A tool whose
catalog entry has no `modes` serves classic calls only. A caller building a codemode program
offers it only tools whose `modes` contain `codemode`, from providers declaring `call-modes/v1`.
A provider that declares only the legacy `agent-run-scopes/v1` is treated as serving codemode on
all its tools until the fleet census retires that capability (section 4a); it receives only
non-delegating runs and no `call_mode` field. The provider, not the daemon, refuses a call to a
tool that does not list the bind's mode, with a terminal `call_mode_unsupported` error whose
detail is `{tool, mode}`.

**Lifetime.** A run scope ends, and the daemon drains its routes with `scope_ended`, at the
first of:
- the owner ends it, by leaving it out of a full sync or naming it in `scope.apply`'s `end`,
  for example when the carrier reports the run finished;
- its `expires_at_ms` passes (section 2);
- the owner replaces it with a higher epoch (a parent re-point is not a new run epoch);
- the owner restarts and leaves it out of its first full sync, which replaces the owner's whole
  set (section 3).

The daemon never ends a scope because its parent ended. The children stay live, read
`parent_state: ended`, and their routes drain with `scope_parent_ended` (section 3). The
owner therefore keeps the link current:
- When the head's epoch changes, the owner re-points the run scope's `parent` at the new epoch
  in the same sync that changes the head's epoch, because it builds each sync from the head's
  current record. The run scope keeps its own epoch. This avoids drains only when the run's
  owner also owns the head's scope: then the link stays `linked` and no run route drains, and
  a bind still in flight is refused `scope_changed` and re-opened. When another owner holds the
  head's scope, the re-point comes in a later sync, after the run's routes have drained; the
  link then reads `linked` again for new binds. A route bound before the re-point keeps the old
  parent epoch in its stamp.
- When the head's scope really ends, the owner ends that head's run scopes.

A transient reconnect of a host, carrier or provider closes routes but never changes a scope
epoch: epochs come only from the owner's records (section 2). The run scope and its link stay
as they were, and the carrier re-opens its routes.

A drain does not stop a call already delivered (section 7). The provider answers every
in-flight call with a terminal frame and stops work the run started once a terminal
`scope.watch` state/event or `scope.describe` confirms the scope ended.

**What a provider must do,** in addition to section 7:
1. Declare `call-modes/v1`, list `codemode` only on tools it will serve inside a program, and
   refuse every other tool with `call_mode_unsupported`.
2. Take the Fonso and the run only from the stamp's `attributes.agent_id` and
   `attributes.run_id`, never from arguments. A project root or session in the bind's identity
   is configuration, never authority. The stamp does not list carriers: the daemon has already
   checked that the opener, stamped as the bind's principal, is the owner or a listed carrier.
3. Grant no more than the Fonso's own access: the same policy, grants and limits as the Fonso's
   direct calls, or narrower.
4. Refuse new calls on a route whose stamp reads `parent_state: ended`. The daemon still admits
   binds to a live scope whose parent ended and stamps them that way. A `pending` link is
   unverified and grants nothing.
5. Refuse with a typed reason when serving a call needs state about the Fonso that the provider
   cannot resolve, never serving from stale state.
6. Record `agent_id` and `run_id` in its audit for every call.

**Finding the Fonso's own access.** Obligation 3 needs the Fonso's access context: its project
root, policy and grants. Every provider finds it the same way. It uses the run's stamped
`parent` (owner, ref and epoch, with `parent_state: linked`) only to locate the head's scope.
It then finds its own live route bound under that head scope at the epoch the link names,
requires that route's stamp to carry an `attributes.agent_id` equal to the run's stamp's, and
derives the Fonso's access from that route. When there is no such live route, `parent_state`
is not `linked`, that route's stamp has no `agent_id`, or the two `agent_id`s differ, the
provider refuses the call with a typed, terminal error (obligation 5). A parent without an
`agent_id` is not a head scope, and a run is never opened under anything else. The parent link
confers nothing by itself: authority comes only from the Fonso's own route. Both `agent_id`s
can be compared because the daemon sets one only for a full authority owner or a checked
narrow flow record (section 2). A run route bound before a re-point names the head's old epoch, so its calls are refused this way
until the carrier re-opens it and gets a stamp naming the new one.

A provider's own tests pin, each failing by name when its rule is removed: a codemode call to a
tool without `codemode` in its `modes` is refused `call_mode_unsupported` with `{tool, mode}`;
a Fonso named in the arguments never replaces the stamp's `agent_id`; and a route stamped
`parent_state: ended` serves no new call.

## 5. Reading: `scope.describe` and `scope.watch`

`scope.describe {owner, ref}` answers:
- `status`: `live`, `ended` (tombstoned since this daemon incarnation, or past its deadline) or `not_live`;
- `scope_epoch` for `live` and `ended`;
- `daemon_incarnation`;
- `owner_synced`: whether this owner has synced since this incarnation started;
- `owner_configured`: whether the owner is a module in the supervisor's roster;
- for `live`, the same fields as the stamp.

For a live billed child, describe includes `billed_to_parent: true` and the effective
`parent_state`: `linked` includes derived billing values when present and supported by the
reader; `pending` and `ended` include neither a Fonso nor a project. `status` still describes
the child itself, not the parent link.

Describe does not sweep, but it checks the deadline: a past-deadline scope reads `ended` with
its epoch before the next sweep records the tombstone. Its live stamp includes `expires_at_ms` when set. There is no reader
capability gate for the deadline or `attributes.run_id`. Rust stamp readers ignore unknown
top-level fields, and Swift's management reply path preserves extra stamp fields. The
TypeScript client has no describe API or reply decoder. The deadline can therefore be
returned without a new reader-first window. Pre-0.30 readers whose `ScopeAttributes`
reject unknown fields cannot decode such a reply; run writers must wait for the rollout
window in section 8.

`attributes.on_behalf_of_agent` is returned by describe only when the calling module's
registered manifest provides `scope-on-behalf-of/v1`. The daemon strips it for every
other reader, including one declaring only `call-modes/v1`, because older Rust nested
`ScopeAttributes` decoders reject unknown fields. The scope owner's capability does not
grant the reader support. Unregistered client connections are refused `not_registered`
and never receive a stamp. Writers need not wait for legacy readers to upgrade.
The Rust SDK exposes the attribute on both
`RouteBindRequest.scope.attributes` and `ScopeDescribeReply.scope.attributes`.
The TypeScript provider exposes it on `RouteBindRequest.scope.attributes`; the TypeScript
client has no describe decoder. Swift's management decoder preserves unknown stamp fields.

Describe similarly returns `attributes.flow_version`, `attributes.flow_code_hash`
and `attributes.flow_install_id` only for a caller whose registered manifest
provides `flow-identity-scopes/v1`. It strips all three for every other reader,
including the scope owner if it has not declared reader support.

For the configured federated owner, describe requires the caller's manifest to declare
`scope-federated/v1`; otherwise it returns `scope_federated_unsupported`, never the kind or
attributes. Every declaring registered module may describe any federated scope, regardless of
whether it has ever served a route. This also applies after a daemon restart: before the
owner re-syncs, it receives `not_live` with `owner_synced: false`, not a service-history refusal.
The capability gate applies even to the owner and even before its first sync.

How a reader holding something bound to `(owner, ref, scope_epoch)` decides, in this order:
1. `live` with the same `scope_epoch`: use it.
2. `live` with a different `scope_epoch`: a new session under a reused ref. Refuse by name; the
   old binding is dead.
   One reader goes on instead: a model runner that keeps a session for the scope's owner. If the
   epoch is a later one, and the scope's flow, run and agent are those of its session, it opens
   the session's further routes under it. The owner gives a session's ref only to that session, and
   raises the epoch when, for example, a refused move brings the session back. The rule is in the
   contract of the runner role (`cortexkit-role-llm-runner`, §9).
3. `ended`, or `not_live` with `owner_synced: true`: refuse by name, and the binding is dead. An
   owner's first sync of an incarnation is its full set, so a ref missing from it is ended even if
   its tombstone was lost to a restart or evicted.
4. `not_live` with `owner_synced: false` and `owner_configured: true`: not re-synced yet. Hold,
   and refuse as `scope_unverifiable` past the reader's own bound.
5. `not_live` with `owner_configured: false`: the owner will never sync. Refuse the action.
In cases 2 and 3 the reader may delete what it stores for that binding. In cases 4 and 5 it keeps
it. As a backstop against an owner that never returns, every stored binding also has its own
expiry.

**Two different holds.** A live call that meets case 4 waits within its caller's deadline and at
most 45 s, then refuses `scope_unverifiable`. A stored approval is different: it is kept, not
refused, for as long as its own expiry allows, and it executes only after a later read answers
case 1. The 45 s bound applies to a call waiting now, never to a stored approval.

### Lifecycle: `scope.watch`

A provider may replace periodic lifetime reads with a channel-0 subscription:
`{op:"scope.watch", scopes:[{scope_ref:{owner, ref}, epoch}, ...]}`. It watches at
most 256 selectors and a registered connection may hold at most 16 watches. The
set is immutable; cancel and reopen to replace it. The initial nonterminal
`RESPONSE` is `{op:"scope.watch", scopes:[{scope_ref, epoch, status, by_epoch?}]}`:
- `live`: the requested epoch is live;
- `superseded`: a higher epoch is now live, named by `by_epoch`;
- `ended`: the requested epoch, or a later epoch of the ref, has a retained
  tombstone and the requested epoch is no longer live;
- `unknown`: the daemon cannot establish the requested epoch's state, including
  a never-seen ref or an epoch newer than the known record. Tombstone eviction
  and daemon restarts can lose history. Unknown is never a reason to revoke work.

The snapshot uses exactly describe's reader authorization, including its
registration-channel checks and federated capability gate. A selector the
caller cannot describe is indistinguishable from an unknown one, before and
after its scope ends, and never produces pushes. Every registered module can
describe ordinary scopes today; watch adds no ownership or service-history rule.

Subsequent `STREAM_DATA` pushes are
`{op:"scope.watch", event:"ended"|"superseded", scope_ref, epoch, by_epoch?}`.
Expiry and explicit/omitted ends produce `ended`; a live epoch replacement
produces `superseded` with its new epoch. The first terminal event for each
selector is latched once, even behind backpressure. Initial terminal entries
are not repeated as pushes. Same-epoch content changes produce no event.

A head's epoch move does **not** end its live worker children. A worker re-parented
to the new head epoch in the same sync keeps its own epoch and its live routes
(section 4b); there is no worker `ended` or `superseded` push. Without a re-point,
its link becomes `parent_state: ended` and its routes may drain, but the child
scope itself still stays live. Only ending/replacing that child's own epoch
produces a terminal event for its watch.

Cancellation, disconnection and route-credit behavior mirror `catalog.watch`;
there is no durable history or cursor. On reconnect, register and open a fresh
watch. The Rust API is `ModuleHandle::scope_watch` on the registered connection,
not a separate `SubcConsumer`. The TypeScript provider reader API remains a
follow-up. Wire examples, limits and refusal codes are in
[`control-plane.md`](control-plane.md#scope-lifecycle-watches).

### Service history: `scope.served_by`

The daemon advertises `scope-served-by/v1` in HELLO_ACK `subc_capabilities`
and `server.describe`. A registered module can ask about its own scope epoch:

```json
{"op":"scope.served_by","scope_ref":"session-42","scope_epoch":7,"module_id":"aft"}
```

The reply carries `op: "scope.served_by"`, `answer`, and `daemon_incarnation`
(the same incarnation as `scope.describe`). `answer` is an open string:

- `served`: the target acknowledged `route.bind` under exactly this owner, ref
  and epoch, or is the verified reserved-prefix owner of that target registration.
  A refused or unacknowledged bind never counts.
- `not_served`: the epoch is tracked and that module has no service credit.
- `unknown`: the epoch was never registered, ended, expired, was replaced, or
  has not been re-registered since this daemon started.

Only `served` is affirmative; future answer strings must not grant access.
History survives route closure and same-epoch updates, but ends with the epoch
and is never persisted. Re-registering an epoch after daemon restart starts
with an empty history, not a carried-over `served`.

When a target's HELLO was admitted under a reserved prefix by verifying the
prefix owner's spawn nonce, an accepted bind credits both the target module id
and that verified owner. The owner is captured on the connection registration;
an id that merely starts with a prefix, a later prefix-policy change, or a nonce
verified for an exact-id reservation does not confer prefix-owner credit. This
rule applies to every reserved prefix, not just federation's `fed:` namespace.

The owner is implied by the sending module's registration (`reserved:<module>`),
never supplied in the request. Another module querying the same ref and epoch
reads only its own namespace and gets `unknown` if absent there, even if another
owner has a live, served scope. There is no cross-owner existence oracle.
An unregistered connection is refused `not_registered`.

Rust modules use `ModuleHandle::scope_served_by(scope_ref, scope_epoch, module_id)`.
The non-exhaustive `ScopeServedByReply` exposes `ScopeServedByAnswer`, including
`Other(String)` for future values. Without the advertised capability the SDK
returns `ScopeCallError::NotSupported` without sending anything.

## 5a. Refusals and drains

Every refusal the scope feature adds, in one place. "Retryable" means nothing was sent; the
caller may re-open within its own deadline.

| Code | Where | Meaning | Retryable |
|---|---|---|---|
| `scope_not_synced` | `route.open` | the configured owner has not synced since this daemon incarnation | yes |
| `scope_changed` | `route.open` commit | the record changed between admission and commit | yes |
| `scope_not_live` | `route.open` | the owner synced and the ref is not in its set, the owner is not configured, or the live epoch's deadline has passed | no |
| `scope_ended` | `route.open`, admission or commit | the named epoch is not the live one, or the scope ended | no |
| `scope_parent_pending` | `route.open` | a billed scope's parent link is not verified yet | yes |
| `scope_parent_ended` | `route.open` | a billed scope's effective parent link has ended | no |
| `scope_epoch_required` | `route.open` | the open named no epoch | no |
| `scope_bind_proof_required` | `route.open`, admission and relay re-check | the record has a hash but no proof was supplied | no |
| `scope_bind_proof_mismatch` | `route.open`, admission and relay re-check | proof malformed or digest differs from the stored hash | no |
| `scope_epoch_in_use` | `scope.sync` / `scope.apply`, per record | conditional epoch/proof replacement has routes, in-flight binds or connected presence holders | no |
| `scope_not_carrier` | `route.open` | the opener is not the owner or a carrier, or not targeted at this module | no |
| `target_flow_unsupported` | `route.open`, admission and relay re-check | a flow scope's target provides neither `call-modes/v1` nor `flow-scopes/v1` | no |
| `target_federated_unsupported` | `route.open`, admission and relay re-check | a federated flow or run claim targets a module without `scope-federated/v1` | no |
| `scope_federated_unsupported` | `scope.describe` | the reader lacks `scope-federated/v1` for the federated owner | no |
| `scope_federated_changed` | per upsert in sync or apply | paired-peer facts or remote claim identity changed within an epoch (not remote display names) | no |
| `target_personal_unsupported` | `route.open`, admission and relay re-check | the target of a personal scope lacks `scope-personal/v1` | no |
| `scope_personal_unsupported` | `scope.describe` | the reader of a personal scope lacks `scope-personal/v1` | no |
| `scope_personal_changed` | per upsert in sync or apply | `personal` was added or removed within an epoch | no |
| `catalog_update_frozen_capability` | `catalog.update` | adding or removing `scope-federated/v1` or `scope-personal/v1` on the same connection; re-register to change it | no |
| `target_agent_run_unsupported` | `route.open`, admission and relay re-check | a Fonso run's target provides neither `call-modes/v1` nor `agent-run-scopes/v1`, or the run delegates and the target lacks `call-modes/v1`, or a worker run's target lacks `worker-runs/v1` | no |
| `scope_unsupported` | carrier, before opening | the daemon does not advertise `scopes/v1` | no |
| `not_registered` | `scope.sync`, `scope.apply`, `scope.describe` | the connection has no module registration | no |
| `scope_sync_not_authority` | `scope.sync`, `scope.apply` | the connection fails the owner's authority check | no |
| `scope_sync_required` | `scope.apply` | this connection must first take authority through an accepted full sync | no |
| `scope_sync_stale` | `scope.sync`, `scope.apply` | the generation is not larger than the last accepted | no |
| `invalid_control_body` | whole sync or apply | an empty or duplicate ref, a ref in both apply lists, a malformed flow/run/federated identity field, or `personal` present with a value other than `true` | no |
| `scope_live_limit_exceeded` | whole sync or apply | an input list or resulting live set exceeds 10,000 scopes | no |
| `scope_attributes_too_large` | whole sync or apply | a record's attributes exceed 4 KiB | no |
| `scope_epoch_regressed` | per upsert in sync or apply | the epoch is lower than the one held | no |
| `scope_attribute_not_permitted` | per upsert in sync or apply | a gated attribute from an unauthorized owner; a flow-scope owner setting `on_behalf_of_agent` or `run_id`, omitting `flow_id`, using a kind other than `head` or `ephemeral`, omitting installed identity on a gated `head`, or omitting `expires_at_ms` on a gated `ephemeral`; a federated kind/owner/attributes mismatch; local identity on a federated scope; `on_behalf_of_agent` with `agent_id`, `delegates` or `flow_id` (including a run carrying both attributions); or installed flow identity incomplete or without `flow_id` | no |
| `scope_flow_identity_changed` | per upsert in sync or apply | `flow_version`, `flow_code_hash` or `flow_install_id` added, changed or removed within an epoch | no |
| `scope_carrier_targets_invalid` | per upsert in sync or apply | a carrier's target list is empty or has more than 16 entries, or is omitted on a federated or personal scope | no |
| `scope_delegates_without_agent` | per upsert in sync or apply | `delegates: true` without `agent_id` | no |
| `scope_run_id_without_agent` | per upsert in sync or apply | `run_id` with neither `agent_id` nor `on_behalf_of_agent` | no |
| `scope_run_id_with_flow_id` | per upsert in sync or apply | both `run_id` and `flow_id` | no |
| `scope_run_id_delegates` | older peers' record validation only | legacy refusal for `run_id` with `delegates: true`; retained as a stable code, no longer emitted by this daemon's validation | no |
| `scope_parent_not_permitted` | per upsert in sync or apply | `billed_to_parent` without a parent; the parent's owner has synced and the child owner lacks permission or the parent epoch is not live; a cycle; a `parent` or `child_owners` link crossing the federated owner boundary; or a link violating the personal parent rule | no |
| `scope_billing_identity_changed` | per upsert in sync or apply | the record tries to change the billing mode or verified billing identity for a retained ref | no |
| `scope_kind_changed` | per upsert in sync or apply | `kind` differs from the held record at the same epoch | no |
| `scope_epoch_ended` | per upsert in sync or apply | the ref@epoch has an owner-ended tombstone | no |
| `scope_expired` | per upsert in sync or apply | the ref@epoch has an expiry tombstone, or a new epoch's deadline is at or before wall now | no |
| `scope_expiry_immutable` | per upsert in sync or apply | the deadline was added, removed or changed on a live epoch | no |
| `scope_expiry_too_far` | per upsert in sync or apply | a new epoch's deadline is more than 24 hours ahead | no |

Only the target-unsupported and other route-open codes above participate in the route-open
retry decision table. Per-record and whole-call scope codes do not; `scope_expired` is never
an admission code. An apply end's `not_live` is a successful entry outcome, not a refusal.

A hold for `scope_not_synced` is bounded by the opener's own deadline and at most 45 s; a stored
approval is kept, not held, as in section 5. There is no separate daemon-side hold.

Which live routes a record change drains:

| Change in a sync, apply or expiry sweep | Routes drained | `route.closed` reason |
|---|---|---|
| scope omitted, explicitly ended, expired, or replaced by a higher epoch | every route under it | `scope_ended` |
| a carrier entry removed | that carrier's routes | `scope_carrier_removed` |
| a module removed from a carrier's `targets` | that carrier's routes to that module | `scope_carrier_removed` |
| `delegates` changes in either direction | every route under it | `scope_delegation_changed` |
| `agent_id` changed | every route under it | `scope_delegation_changed` |
| `on_behalf_of_agent` added, changed or removed | every route under it | `scope_delegation_changed` |
| `flow_id` changed | every route under it | `scope_delegation_changed` |
| `run_id` changed (including added or removed) | every route under it | `scope_delegation_changed` |
| any other flow field, kind or `owner_authorized` changes in-place | every route under it | `scope_delegation_changed` |
| `parent_state` becomes `ended`, including when a late parent fails the personal parent rule | every route under the child | `scope_parent_ended` |
| a billed link goes from `linked` to `pending` while resolving a new parent | every route under it | `scope_parent_ended` |
| anything else (`child_owners`, a carrier or target added, `parent_state` from `pending` to `linked`, an unchanged record) | none | |

A route whose stamp names an older `version` but is not in a drained row stays up: its stamp
still grants no more than the current record does.

Immutable field changes (such as kind, installed flow identity or `personal`) are refused at the same epoch;
an accepted higher epoch closes the old routes as `scope_ended`. Owner-list changes currently
require a restart, which closes all routes. The drain predicate also covers these identity
inputs so a future in-place policy update cannot leave a route using outdated scope identity.

## 6. State, locking, restarts and upgrades

State, all in memory:
- in the scope table: records keyed `(owner, ref)`, per-owner authority connection, generation,
  `owner_synced` and the tombstones since this incarnation, with cause `expired` or
  `owner_ended`. All tombstones share the same bounded oldest-first eviction;
- in the forwarding table: each pending bind's and each route's scope tag `(owner, ref,
  scope_epoch, version)`, and the index from a scope to its routes.

For `scope.sync` and `scope.apply`, the control handler resolves workdir paths
before taking the scope write lock. It passes canonical records and per-record
`invalid_workdir` refusals to the table, which performs no filesystem work.
Slow path resolution therefore cannot hold the lock needed by unrelated scoped
route admissions. Refused records retain their previous state while valid
siblings apply, just as for the table's other per-record refusals.

Lock order is scope table, then forwarding table, always. Commit already holds the forwarding
write lock and never takes the scope lock: it compares the pending bind's captured tag with the
record's current `(scope_epoch, version)`, which a sync, apply or expiry sweep publishes into the
forwarding table in the same step that changes the record. Ending or changing a scope: take the scope write lock, update
the record, then take the forwarding write lock and publish the new `(scope_epoch, version)`. Every
pending bind tagged with the old version is then refused at commit (`scope_changed`, or
`scope_ended` if the scope ended). Live routes are drained only as the table in section 5a says, on
every endpoint including superseded endpoints of a swap: a change in the "none" row, such as adding
a carrier, leaves every live route and its in-flight calls alone. A commit before the publish is
covered by the drain rule; a commit after it sees the new version and refuses.

**Restarts and upgrades are the same case for scopes.** The table starts empty, every
`owner_synced` is false, `daemon_incarnation` is new, and readers hold as in section 5. The
The in-place upgrade does not carry routes or pending
binds and gives the new process a new daemon id, so it does not hand over scope state: owners
re-sync and subscribers take a new snapshot, exactly as after a restart. `version` restarts, which
is safe because it is only ever compared within one incarnation. `scope_epoch` does not: the owner
re-sends it, so a stored approval survives a restart when the same session comes back, and dies
when a new session reuses the ref.

Absolute expiry does not restart with the daemon. Owners re-send the same deadline with the
same epoch, and the fresh store refuses it once passed. Tombstones are not persisted, so the
daemon cannot recognise an expired epoch re-sent without its original deadline after a restart
or tombstone eviction. A fresh store accepts an absent or future deadline. Periodic expiry
uses the same wall-clock source as accepted calls and admission; a timer only prompts a sweep.

## 7. What providers must do

### Providers declaring `scope-federated/v1`

The capability promises the following behaviour, not just a decoder for the new kind:

- A federated caller is never a local Fonso. Never apply local-Fonso grants to it.
  Gate on stamped `peer_class`, not a harness string. The remote claim is trusted exactly
  as far as the pairing: it means the paired stack asserts that identity, not that this
  computer independently verified the remote Fonso.
- Refuse a federated stamp whose `parent_state` is present and not `linked`, including
  the pending state after restart.
- Keep federated grants separate from module and local-Fonso authority, within the same
  permission evaluation for the action and under the provider's normal ceilings and severity rules. An action
  may remain local-only; declaring the capability need not expose all authority remotely.
  A provider that otherwise refuses the federation carrier at bind admits it only when a
  federated stamp is present, and continues refusing unstamped routes.
- Key standing grants on fingerprint, pairing id, peer class and an explicit selector:
  `claimless` matches only absent claims; `exact_claim` matches Fonso id, worker
  (`owner_module_id`, `worker_ref`), or all four flow fields; `all_claims` must be explicitly
  chosen by the person. Unknown selectors match nothing. Run claims are one-call attribution
  and never match any standing grant, including `all_claims`. Peer name and worker
  `on_behalf_of` are display only. Re-pairing and reclassification cannot inherit old grants.
- Check the pairing's base scope (`fed-base:<fingerprint>:<pairing_id>`) before applying a
  grant, listing it, or committing a consent answer. A definitive ended or synced-not-live
  answer invalidates the grant; an unsynced/unconfigured owner or failed describe refuses
  use and consent commit and fails the entire grant-list call, rather than returning a
  misleading partial list. A provider with no federated grants need not make that check.
- An unstamped route from the federation carrier is still interpreted by the existing
  harness rules: `callosum-self` denotes its own local calls; `fed-<class>:<fp>` denotes
  legacy forwarding. Apply those rules or refuse; never turn a forwarded peer into module
  authority. Neither unstamped case matches a federated grant.

Only declare the capability once all these rules are implemented. Deploy readers before the
federation owner begins creating scopes; until then existing routes and stamps are unchanged.

### Providers declaring `scope-personal/v1`

- Read `scope.attributes.personal` on every bind. Only `true` is a personal chat; anything else is managed.
- For a personal chat, ask the person in their own app and never file a card with Approvals. Keep no lasting answer in CortexKit.
- Give it no saved key, no sign-in and no permission of a Fonso, and never let its answers count for a Fonso, also not in
  the same project.
- Don't check or record a spending limit, and don't report its use as CortexKit's.
- A model runner that runs chats on CortexKit's own accounts doesn't declare it.

### All scope-aware providers

- Read identity only from the bind stamp, never from a request payload.
- Act as a Fonso only when `delegates` is true, `agent_id` matches, and `owner_authorized` is
  true. `agent_id` alone is identity, never
  permission to act.
- A provider opting into `call-modes/v1` reads the mode on every bind, handles all three known
  modes, refuses unknown modes and enforces its own per-tool mode restrictions (section 4a).
  A legacy `agent-run-scopes/v1` provider receives only non-delegating runs, so `run_id` is
  identity, not permission to act as the Fonso. A declarer may receive a delegating run and
  applies the same `delegates`, `agent_id` and `owner_authorized` checks as for any scope.
  A run's expiry drains routes but cannot recall a call already forwarded, just like any
  other scope end; providers can use the stamped deadline to cap work to the remaining time.
- Bind stored approvals and grants to `(owner, ref, scope_epoch)`, and decide on them as in
  section 5.
- Treat the route's stamp as fixed for the route's life. A change that revokes authority drains
  the route (section 3), so no new call arrives on it.
- **A drain does not stop a call already delivered.** The daemon never reads data-plane request bodies and
  cannot recall a frame it has forwarded; a drained route's in-flight call may still run in the
  module. So stopping work is the provider's job. The operator ruled (triage row T19) that a
  revocation stops running work, not only new calls:
  - a provider that holds a call past its own reply (an approval, a deferred execution) re-checks
    the scope at the point of execution;
  - a provider running work under a scope that outlives the call (AFT's foreground and background
    commands, Cerebellum's open browser, a Broca run) ends it when the scope is revoked, and
    reports it by name (`killed (scope revoked)`, `closed (scope revoked)`, the run sealed
    Interrupted);
  - **the trigger is a terminal `scope.watch` state/event, or `scope.describe`, never a route close alone.** The
    route GOODBYE a module receives has an empty body and carries no reason, and routes close for
    ordinary reasons too (a module restart, a daemon upgrade, a client reconnect), on which work
    must survive. On older daemons without `scope.watch`, when a route stamped with a scope closes, the provider asks `scope.describe`
    for that scope and ends the work only on a definitive answer (section 5, cases 2 and 3). A
    `not_synced` answer, as after a daemon restart, holds and ends nothing. A carrier removed or
    `delegates` turned off leaves the scope live, so its work is not ended by this rule. Work with
    no open route under the scope uses `scope.watch` to retain lifetime coverage;
    on older daemons it checks `scope.describe` periodically instead. A lost watch
    or `unknown` snapshot holds work; neither proves the scope ended.

## 8. Compatibility

Protocol 0.36 makes Rust `ScopeKind` non-exhaustive and adds `Federated`; when upgrading a
crate pin, add a wildcard arm to any exhaustive match. The new peer-class and remote-claim
enums are non-exhaustive from their first release. Construct claims through `RemoteClaim`
constructors and include `..` when matching their non-exhaustive struct-like variants.
Wire rollout remains readers-first:
non-declaring targets receive no federated stamps, and older strict attributes decoders
continue reading the non-federated stamps they can receive.

Two intentional behavior changes apply: turning `delegates` on within an epoch now drains
existing routes, just as turning it off does; and describing a scope owned by the configured
federated owner without `scope-federated/v1` is refused, including before the owner re-syncs.

Installed flow identity uses a readers-first rollout: upgrade the daemon first,
then upgrade readers and have them declare `flow-identity-scopes/v1`, then let
the appropriate full or narrow flow authority owner set all three fields. Owners wait for the daemon to
advertise that capability in HELLO_ACK `subc_capabilities` or `server.describe`.
Older strict `ScopeAttributes` readers receive stamps without the new fields;
scopes without installed identity serialize byte-identically to before.

A provider requiring scope identity refuses a bind without the daemon's scope stamp (§5). Scope owners and their authorized carriers—the modules allowed to open routes for an owner—use scopes only when the daemon advertises `scopes/v1`; failure to open a stamped route returns `scope_unsupported`, never an unscoped fallback.

A caller may retry route-open refusals `scope_changed`, `scope_not_synced`, and `scope_parent_pending`. Older SDKs have a closed retry-code set, so an unrecognized code terminates the call rather than retrying without its scope stamp. Before watching lifetime changes, check the exact `scope.watch` op in HELLO_ACK; the older `scopes/v1` capability alone does not advertise it.

Before sending expiry, deltas or run identity, owners check HELLO_ACK's advertised module ops for `scope.apply` (§11). That operation shipped with `expires_at_ms` and `run_id` in subc-protocol 0.30.0, so its presence is their support check; older full-sync bodies without deadline or run ID still decode unchanged.

The daemon sends run-scoped binds only to providers declaring `call-modes/v1` or `agent-run-scopes/v1`; a delegating run requires `call-modes/v1`, and a worker run requires `worker-runs/v1`. Owners register worker runs only with a daemon advertising `worker-runs/v1`; older daemons refuse a `run_id` without `agent_id`. Before writing run scopes, owners upgrade any reader using subc-protocol versions older than 0.30.0 that can describe the owner's scope references, because those readers reject unknown `attributes.run_id` fields.

Callosum removes `flow-scopes/v1`, `agent-run-scopes/v1`, and `call-modes/v1` declarations from manifests it re-exports: a remote provider's ability to read these bind fields must not claim that the intervening federation relay can read them.

Rust providers upgrade their wire crates before declaring `call-modes/v1`, construct scope stamps with `ScopeStamp::new` and its setters instead of struct literals that must enumerate every new optional wire field, and handle optional `call_mode` in raw `RouteBind` values. The TypeScript provider reads `scope` and `call_mode` as the Rust SDK does and has no `scope.describe` reply decoder; Swift preserves describe deadlines in management replies but has no provider-side `route.bind` decoder.

For a provider declaring new and legacy capabilities, an older-daemon bind may omit `call_mode`; the SDK then derives codemode for run scopes, flow mode for flow scopes, and classic mode for plain or unscoped binds (§9). Owners send delegating run records only after deploying a daemon that supports delegating runs.

## 9. Tests

Each fails by name when its rule is removed:
- only the owner or a listed carrier is admitted; `direct` can neither sync nor own;
- an open without `scope_epoch`, the owner's included, is refused `scope_epoch_required`;
- a change of `kind` at the same epoch is refused `scope_kind_changed`; re-sending a tombstoned
  epoch is refused `scope_epoch_ended` or, for expiry tombstones, `scope_expired`;
- a child synced before its parent's owner is accepted as `pending`, becomes `linked` or `ended`
  when the parent's owner syncs, and is never refused for the order; every restart ordering of
  parent and child owners is tested;
- a parent ending drains its children's live routes with `scope_parent_ended`;
- billed children admit no bind until the parent is verified, then stamp only the derived billing
  identity; same-identity re-points do not drain, and an ended link refuses further opens:
  `billed_scope_wire_samples_from_daemon` (`crates/subc-daemon/src/scope_billing_control_tests.rs`);
- billed scopes cannot supply their own attribution, flow or run identity, or skip the parent gate;
  ref identity and mode survive a higher epoch and an ended record, and pending or changed
  parent identities settle without minting new attribution:
  `billed_scope_refuses_each_incompatible_member_even_for_an_authority_owner` (`crates/subc-daemon/src/scopes/billing_tests.rs`),
  `billed_scope_identity_and_mode_stay_fixed_across_epochs_and_ends` (`crates/subc-daemon/src/scopes/billing_tests.rs`),
  `billed_scope_chain_waits_for_upstream_sync_and_drains_on_in_place_change` (`crates/subc-daemon/src/scopes/billing_tests.rs`), and
  `billed_scope_pending_repoint_rechecks_identity_when_the_new_owner_syncs` (`crates/subc-daemon/src/scopes/billing_tests.rs`);
- bind capability gates, a stale parent epoch with either restart sync order, and a parent ending
  between admission and relay are guarded by
  `billed_scope_bind_members_follow_each_targets_capabilities` (`crates/subc-daemon/src/scope_billing_control_tests.rs`),
  `billed_scope_resync_with_an_ended_parent_epoch_never_reaches_a_target` (`crates/subc-daemon/src/scope_billing_control_tests.rs`), and
  `billed_scope_parent_ending_after_capture_refuses_before_relay` (`crates/subc-daemon/src/scope_billing_control_tests.rs`);
- a parent ending after relay still fences the commit:
  `billed_scope_parent_ending_after_relay_refuses_at_commit` (`crates/subc-daemon/src/scope_billing_control_tests.rs`);
- ended billing identities are evicted oldest first without discarding live ones:
  `billed_scope_remembers_live_refs_and_evicts_the_oldest_ended_ref` (`crates/subc-daemon/src/scopes/billing_tests.rs`);
- a parent ending never ends its children: a live child whose `parent_state` is `ended` still
  admits binds, stamped `parent_state: ended`, and its routes drain with `scope_parent_ended`:
  `a_parent_ending_never_ends_a_child_which_still_admits_binds_stamped_ended` (`crates/subc-daemon/src/scopes.rs`);
- re-pointing a live child's `parent` at the new epoch in the same sync that replaces its
  parent's epoch keeps the child's epoch, keeps the link `linked` and drains nothing; a
  re-point in a later sync, after the link ended, makes it `linked` again for new binds:
  `a_child_repointed_in_the_same_sync_stays_linked_and_a_later_repoint_relinks_it` (`crates/subc-daemon/src/scopes.rs`);
- adding a carrier leaves another carrier's in-flight call intact, and a stale pending bind is
  refused at commit;
- a swap candidate never takes sync authority, including one that fails and is rolled back, and
  the serving owner's syncs are accepted throughout;
- an open naming a `scope_epoch` other than the live one is refused `scope_ended`; an open before
  the owner's first sync of this incarnation is refused `scope_not_synced` (retryable), and after
  it, for a ref not in the set, `scope_not_live`;
- an apply changes only its named refs, requires this connection's accepted full sync,
  and obeys the shared generation and per-record checks; a reconnect or promoted connection
  cannot take authority through apply;
- an exact-epoch end drains routes and ends child links without ending the children; any other
  end is `not_live`; accepted empty or ineffective applies still advance generation, and a
  later full sync still ends omitted scopes;
- whole-call refusals, including a resulting live-count overflow, change no records, tags,
  routes, generation or expiry state; at the cap an end or accepted-call expiry frees a slot;
- stepping the injected wall clock and sweeping ends scopes at the deadline, even without an
  authority connection, but leaves authority and generation unchanged; no-deadline scopes
  survive and a backwards step never revives a tombstoned epoch;
- accepted calls sweep only their owner's expired scopes; admission refuses a passed deadline
  without mutating state; describe does not sweep; a swept ref appears once in the call's
  `ended`, its old epoch is `scope_expired`, and a higher epoch is `created`;
- deadlines are immutable on live epochs; the exact 24-hour horizon is accepted, beyond it
  (including `u64::MAX`) is refused, and a fresh store refuses a passed deadline;
- `run_id` obeys the attribute-authority and token checks, requires exactly one of `agent_id`
  or `on_behalf_of_agent` (both and neither are refused), and cannot coexist with `flow_id`;
  a worker run with `delegates` is refused; delegating run records are accepted, and changes
  drain with `scope_delegation_changed`;
- a worker run binds only to a `worker-runs/v1` declarer, which receives `call_mode:
  codemode` and `on_behalf_of_agent` and no `agent_id`; a `call-modes/v1`-only or
  `agent-run-scopes/v1` target is refused `target_agent_run_unsupported`, and the daemon
  advertises `worker-runs/v1`;
- both admission and relay re-check allow non-delegating runs with `call-modes/v1` or
  `agent-run-scopes/v1`, require `call-modes/v1` for delegating runs, and allow flows with
  `call-modes/v1` or `flow-scopes/v1`; unsupported targets receive no bind and a failed
  re-check releases the reservation;
- declarers receive codemode for runs, flow for flows and classic for plain or unscoped
  binds; legacy targets retain scope attributes but receive neither `call_mode` nor
  `expires_at_ms`, even with a deadline; the captured relay endpoint, not an earlier
  admission lookup, chooses the fields;
- a declarer's stamp and a live describe reply carry a set deadline; unknown modes decode
  to `Unknown`, and the SDK derives an absent mode from the scope, including on an
  older-daemon bind to a dual-declaring provider;
- the client sends no apply to an unsupported daemon; apply wire goldens round-trip and
  existing sync bodies without expiry or run identity remain compatible;
- the same ref under two owners is two scopes;
- a gated attribute from an owner in neither `scope_authority_owners` nor
  `flow_scope_authority_owners` is refused;
- a scope ended, or changed, between admission and commit refuses the open, the module's other
  routes stay up, and the reserved pair is released;
- removing a carrier and turning off `delegates` each drain the affected routes;
- ending a scope drains its routes on every endpoint, including a superseded one;
- a swap candidate's sync is refused, promotion changes no scope-table state, the promoted
  connection takes authority with its first full sync, and the superseded connection is refused;
- a restarted owner's first sync replaces at any generation, and an equal or smaller later one
  is refused without changing anything;
- a parent is accepted only from its owner or a principal in its `child_owners`, and only at its
  live epoch; a carrier of the parent is refused; a cycle is refused; a new session under the
  parent's ref makes existing children read `parent_state: ended`;
- re-sending an unchanged record does not move its `version` or drain anything;
- a record refused in a sync keeps its previous state while the rest applies;
- a connection with the owner's current launch nonce takes sync authority from an older launch's;
- a higher `scope_epoch` for a live ref ends the old scope first, a lower one is refused, and the
  same one re-synced after a daemon restart reads as the same session; `describe` separates the
  five reader cases;
- each revocation drains with its own reason; `owner_authorized` is true only for listed owners;
- a targeted carrier is admitted only to its listed modules, an empty target list is refused,
  and removing a live route's target from the list drains it with `scope_carrier_removed`;
- `subscribe` emits `ended`, `changed` and `synced`, and resumes from a snapshot after a
  too-old cursor;
- the tombstone bound evicts and never refuses; the live-scope and attribute bounds refuse.

## 11. Implementation clarifications

The following implementation rules resolve ambiguous wording above; where they differ, this section governs.

- **Where scope operations run.** `scope.sync`, `scope.apply`, `scope.describe` and `scope.watch` are
  module control requests sent on the sender's own registered module connection. For writes, the owner is that registration's
  `module_id`; nothing in a write request body names it. A connection without a registration (`direct`
  and every client connection) is refused `not_registered`, which is how "`direct` cannot own
  scopes" is enforced. `scope.describe` is readable by any registered module, since every provider
  reads it.
- **Authority across a swap is lazy.** Nothing in the table changes at cutover. A connection may
  sync only while the launch nonce it presented at HELLO is the supervisor's recorded spawn nonce
  for its module, compared in constant time. So a swap candidate before cutover, the superseded
  incumbent after it, and a module the supervisor did not spawn are all refused
  `scope_sync_not_authority`. The promoted process's first full sync takes authority and replaces
  the set at any generation; an apply before that sync is `scope_sync_required`.
- **Advertising.** `scopes/v1` appears in both `server.describe` and HELLO_ACK, and HELLO_ACK lists
  `scope.sync`, `scope.apply`, `scope.describe` and `scope.watch` among the module ops (`scope.apply` since
  subc-protocol 0.30.0, `scope.watch` since daemon 0.49.0).
- **Codes this note did not list.** `scope_live_limit_exceeded` and `scope_attributes_too_large`
  refuse the whole sync. `scope_carrier_targets_invalid` (an empty target list, or more than 16) and
  `scope_delegates_without_agent` refuse one record. A duplicate or empty ref in one sync refuses
  the whole sync as `invalid_control_body`. On `route.open`, `scope_epoch` is optional on the wire
  so that leaving it out is refused by name (`scope_epoch_required`), not as a malformed body.
- **Wire shapes.** Principals use subc-protocol's `Principal` object (`{kind, module_id}`), not
  the `reserved:aft` string used in examples above. A carrier is `{principal, targets?}`, with
  `targets` absent meaning any module. Attributes are the closed struct
  `{agent_id?, delegates, flow_id?, run_id?}` (`flow_id` since subc-protocol 0.29.0,
  `run_id` since 0.30.0). Records may carry optional `expires_at_ms` since 0.30.0;
  omitted `expires_at_ms` and `run_id` decode as unset and are not serialized.
  Record types refuse unknown fields. `ScopeEnd` is `{ref, scope_epoch}` and its result
  adds `outcome: ended | not_live`.
- **Parent links.** A link is checked only when it is new: a new record, a new epoch or a changed
  parent. An unchanged re-sent link keeps its state. A pending link settling to `linked` or `ended`
  bumps the child's `version`, so a bind in flight on the child is refused `scope_changed`; live
  routes still drain only when the link ends.
- **Narrowing a carrier.** Changing a carrier from any module to a target list drains that
  carrier's routes to modules outside the new list. It counts as removing the implicit any-module
  grant, alongside the rows in section 5a.
- **One reason per route.** When one sync changes a scope in several ways, the drains combine and
  each closed route gets one reason. Closing every route beats closing some carriers' routes, and
  among the reasons that close every route the order is: scope ended, then parent ended, then
  delegation changed.
- **Removing a child owner.** Taking an owner out of `child_owners` does not end a child already
  linked under it.
- **Configured owner** means present in the supervisor's module map.
- **Old modules.** A stamped `route.bind` decodes in modules built before scopes, because
  `RouteBind` does not refuse unknown fields. A test decodes the golden stamped bind with the 0.26
  shape. TypeScript providers older than `RouteBindRequest.scope` accept it without reading it.
- **Close reasons in older SDKs.** Both SDKs map an unknown `route.closed` reason to
  must-not-reopen (`subc-client-rs` `RouteCloseReason::from_wire`, TypeScript
  `parseRouteCloseReason`), which is right for the four new scope reasons. The Swift client has no
  close-reason decoder.
