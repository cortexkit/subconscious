# MCP-Facade Tool-Surface Policy — Implementation Spec (v2)

Implements §2/§3 of `docs/mcp-gateway.md` for the generic-MCP-host path.
The gateway resolves the tool surface; the daemon still routes opaque bodies.


## 1. What v1 builds

1. **Static-layer policy composition** (module-composed): the facade resolves
   its tool surface from config-home files at session attach.
2. **Per-session sticky surface + pending-changes queue** with the drain
   classes that are honest on this path (§5).
3. **`surface_mode: "search"`** — the discover-on-demand meta-surface.
4. **Per-tool description overrides** (global/harness tiers only; §4.3).

Explicit non-goals for v1: `code` mode (QuickJS), caller-composed dynamic
layers (agent-role/model/session — no trusted caller exists on this path;
`mcp:generic` principals are untrusted and MUST NOT impose policy), any
`policy.set` wire op (no CK app yet; config files are the only writer, same
read-only-consumer model as every other module).

## 2. Harness identity (v2: trusted flag, not client claim)

The harness layer keys on **`ShimHello.harness`** — the existing `--harness`
CLI flag the USER writes into their own MCP client config
(`subc-mcp shim --harness claude-code`), defaulting to `DEFAULT_HARNESS`.

Why not MCP `clientInfo.name`: (a) it is not available at attach — the shim
sends `ShimHello` and the module attaches the session BEFORE MCP `initialize`
flows; (b) it is host-claimed, and a host claiming an unknown name would dodge
a restrictive harness profile. `--harness` is user-authored config (the same
trust origin as the config files themselves), attach-time available, and
host-unspoofable. No wire change needed — the field already exists.

## 3. Raw config schema (normative)

The user and project `subc-mcp.jsonc` files share one schema. The service
delivers these settings to the gateway. The user file is in the CortexKit
settings folder. The project file is `<root>/.cortexkit/subc-mcp.jsonc`.

```jsonc
{
  "surface_mode": "full",            // "full" | "search"; absent = "full"
  "refresh": "on_attach",            // "on_attach" | "immediate"; absent = "on_attach"
  "providers": {
    "<module_id>": {
      "enabled": true,               // tri-state: absent | null (delete tier's setting) | bool (existing)
      "namespace": "aft",            // exposed-name prefix (existing)
      "tools": {
        "default_enabled": true,
        "overrides": {
          // Existing bool shorthand AND the new object form are both valid
          // (serde untagged). bool = enable/disable; null = delete this
          // override entry (existing semantics, preserved).
          "<bare_name>": false,
          "<other_name>": {
            "enabled": false,        // absent = inherit defaultEnabled; null INVALID inside object
                                     // (delete the whole entry with the null shorthand instead)
            "description": "…",      // NEW: model-facing description override; absent = provider
                                     // manifest description; null INVALID (omit instead)
            "mode": "forward",       // forward calls to the provider; "ack_only" acknowledges
                                     // success without calling the provider
            "upfront": true          // load directly; absent = inherit; null INVALID (omit instead)
          }
        }
      }
    }
  },
  "harness": {                       // NEW: per-harness overlay sections
    "<harness_name>": {              // the app, for example "claude-code"; "mcp:claude-code" works too
      "surface_mode": "search",      // may override top-level
      "refresh": "immediate",
      "replace_groups": ["files"],  // user settings only; see §4.1
      "providers": { /* same provider schema */ }
    }
  }
}
```

Use the spelling shown here for Settings. The legacy file converter accepts
older spellings and shorthand.

Unknown fields: rejected — an IMPLEMENTATION REQUIREMENT of this spec, not
current behavior (the shipped Raw structs do not carry `deny_unknown_fields`;
the build must add it at every level of this schema and gate-test it). This is
what makes the reserved `refresh` values and future keys fail loud instead of
silently no-oping. `harness` sections with names not matching the session's
harness are ignored (not validated against a registry — free-form,
lowercase-compared).

## 4. Composition algorithm (normative, monotonic)

### 4.1 Order

```
0. app defaults from the tool's manifest tags
1. global top-level
2. global harness.<h> section
3. project top-level          (narrowing-only, §4.2)
4. project harness.<h> section (narrowing-only, §4.2)
```

Steps 1-2 use the existing later-wins merge (`merge_gateway_config` semantics:
`Missing` no-op, `Null` deletes/resets, `Value` sets). Both are user-authored
files in the user's home — full trust, may grant or narrow.

Every outside app starts without tools marked `host_group.files/v1`,
`host_group.commands/v1` or `host_group.search/v1`. It also starts without
tools in future `host_group.*` groups. The gateway uses the tag after the
namespace separator when there is one. An untagged tool keeps its usual
default. A managed session keeps its existing tool surface.

A user can replace groups under `harness.<app>.replace_groups`. Claude Code
supports `files`, `commands` and `search`. On macOS, Linux and WSL, commands
and search go together. Codex supports commands and search only as a pair.
Other apps do not support group replacement. A tool tagged for both files and
search counts as files in Claude Code and as search in Codex. The gateway
logs ignored groups, and `ck doctor` names them. A project cannot replace a
group.

An explicit user choice still wins, either for the tool itself or with
`default_enabled` for its provider in a user tier. The built-in provider
default does not count as an explicit enable. Project settings can still
narrow the result but cannot show a group tool the user has not enabled.

### 4.2 Project tier is narrowing-only (v2, closes the grant hole)

The project file is in-repo = untrusted (same per-tier-file trust model as
config unification). Its merge is a RESTRICTED operator applied AFTER the
global baseline is fully composed:

- `enabled`: may set `false`. `true` and `null` are DROPPED (with a WARN log
  naming the field) when the baseline has the provider disabled — a project
  cannot enable a provider the user disabled, and cannot null-delete a deny.
  Setting `true` on an already-enabled provider is a no-op (allowed, harmless).
- `tools.default_enabled`: may set `false`; `true`/`null` dropped unless the
  baseline already has it `true`.
- `tools.overrides.<t>.enabled`: may set `false`; `true`/`null` dropped unless
  already enabled in the baseline.
- `tools.overrides.<t>.description`: DROPPED at project tier entirely (WARN).
  An in-repo file rewriting model-facing tool descriptions is a prompt-injection
  channel (the same restriction applies when AFT drops privileged fields from
  project config).
- `tools.overrides.<t>.upfront`: allowed at both tiers, with the project value
  overriding the user value. It controls discovery, not permission, so either
  `true` or `false` is allowed without changing the callable set. An omitted
  field preserves the inherited choice, including in boolean shorthand
  overrides. As with `enabled`, `upfront: null` inside an object is invalid;
  a whole-override `null` follows the existing deletion rules, including the
  project protections for inherited denies, descriptions and ack-only modes.
- `namespace`: DROPPED at project tier (renaming affects collision handling and
  model-facing names — identity-adjacent, global-only).
- `surfaceMode`: project may set `"search"` (strictly narrowing exposure);
  `"full"` when the baseline says `"search"` is DROPPED (widening).
- `refresh`: DROPPED at project tier entirely (WARN). Re-gate finding: letting
  a project set `on-attach` under a global `immediate` would delay the user's
  own revocations (a global disable would not apply until next attach) — an
  in-repo file must not weaken revocation latency. `refresh` is global/harness
  tier only.
- `harness.<app>.replace_groups`: DROPPED at project tier entirely (WARN).

The result is monotone over the PROVIDER-CALLABLE SET: for every provider
tool, callable(project applied) ⊆ callable(global baseline), and no
model-facing string is project-controlled. (`surfaceMode: "search"` changes
the literal MCP tool list to meta-tools plus upfront tools; monotonicity is
stated over what is invokable through whatever surface is exposed, not over
literal `tools/list` names.)

### 4.3 Description overrides

Global/harness tiers only (§4.2). Applied to the MCP `Tool.description` served
to the host. The schema is never overridable (schema comes from the provider
manifest verbatim — existing behavior).

### 4.4 Upfront tool discovery

`upfront` is a per-tool boolean beside `enabled`, `description` and `mode` in
an override object. Without an explicit choice, it is `true` only for provider
`magic-context`'s five tools: `ctx_reduce`, `ctx_expand`, `ctx_search`,
`ctx_memory` and `ctx_note`. Every other provider/tool pair defaults to `false`,
regardless of its exposed namespace. An explicit `upfront: false` opts out of
the built-in default. This does not enable a disabled provider or tool; normal
enablement policy always applies first.

For each listed upfront tool, the gateway merges
`"anthropic/alwaysLoad": true` into the tool's `_meta` object, creating the
object if absent. Other metadata entries, including nested values, are
preserved; an existing `anthropic/alwaysLoad` value is set to `true`. Resolving
`upfront` to `false` leaves metadata untouched and adds no `_meta` key, preserving
the previous JSON bytes for deferred tools. Claude Code uses this vendor key to
[load a tool without tool search](https://code.claude.com/docs/en/mcp#mark-a-tool-to-load-upfront-or-stay-deferred);
other hosts can ignore it.

## 5. Stickiness, refresh, and the liveness exception

### 5.1 Frozen policy at attach

The RESOLVED POLICY is computed once at shim-session attach (the existing
`attach_session` → config read → `desired_session_from_catalog` flow already
does this — v1 formalizes it) and frozen for the session.

### 5.2 The liveness exception

POLICY is frozen; LIVENESS is not. Catalog changes (provider registers,
provider GOODBYE/dies) continue to mutate the served surface immediately and
emit `tools/list_changed`, exactly as today. Rationale: a dead provider's tools
are not servable regardless of policy, and a newly-live provider that the
frozen policy enables was always intended to be present (its absence was an
outage, not a decision). The frozen object is the POLICY (which tools WOULD be
exposed); the served list is `frozen_policy ∩ live_catalog`.

While a session is open, the gateway follows `catalog.watch` and fetches the
catalog when its generation has changed, at most every half second. All sessions
get the same fetched copy, and each applies its own policy to it. With a service
that refuses the watch, it fetches the catalog every two seconds. Without a
session it does neither. Tests:
`a_quiet_session_asks_for_nothing_and_still_hears_of_a_change` (`crates/subc-mcp/src/catalog_feed/tests.rs`) and
`sessions_with_different_rights_filter_the_same_fetched_catalog` (`crates/subc-mcp/src/catalog_feed/tests.rs`).

Tool tags are live like tool declarations: each refresh applies the session's frozen settings to the latest tags and sends no tool-list notice if its tool list stays the same.

### 5.3 Refresh modes

Config-file edits during a live session do not change the frozen policy;
they become a PENDING change applied per the session's `refresh` mode:

- **`on-attach` (default)** — applies at the next shim-session attach (new
  conversation/process). Zero mid-session CONFIG-POLICY churn (catalog
  liveness still moves the served list, §5.2); the MCP analogue of
  "ride the next hard bust" (a fresh session IS a cold cache). Requires no
  persisted queue: config is the durable source; recompute at attach.
- **`immediate`** — the module re-reads config lazily on request activity
  (mtime check, no watcher thread). On change: recompute the policy, update
  the session's frozen policy in place, emit `tools/list_changed`. The host
  re-fetches and its next request pays the prefix bust. Sequencing note: the
  recompute happens BEFORE dispatching the request that triggered the mtime
  check, so a call to a just-disabled tool fails closed (`unknown tool`) even
  within the triggering request.

`on-hard` / `on-soft` remain reserved (§3) for the owned-path integration.

## 6. `surface_mode: "search"`

When the resolved mode is `search`:

- `tools/list` returns `tools_search` and `tools_invoke`, plus every enabled,
  live tool resolving to `upfront: true`, listed directly with the `_meta` key
  described in §4.4.
- **The outer `tools/call` dispatch accepts those meta-tool names and the
  listed upfront tool names**. Other resolved per-tool bindings remain PRIVATE,
  reachable only through `tools_invoke`; a direct call on a deferred tool name
  returns the same error as a nonexistent tool. Upfront tools remain reachable
  through both `tools_search` and `tools_invoke` as well.
- `tools_search { query: string, limit?: number }` → ranked matches over the
  resolved enabled set: `[{ name, description, input_schema, execution_mode }]`.
  Lexical matching (name + description substring/token). Deterministic order
  (rank, then name) — the result feeds model context.
- `tools_invoke { name: string, arguments: object }` → looks up the private
  table; on hit, routes exactly as a direct call (same translate-free
  RouteToolCallRequest path, same error envelopes). On miss — including
  policy-disabled, catalog-dead, and never-existed — returns the identical
  `invalid_params("unknown tool '<name>'")` error (§8: "indistinguishable"
  means this exact single error path, not a family of similar messages).

### 6.1 Meta-tool name reservation

`tools_search` and `tools_invoke` are RESERVED exposed names in every mode.
Upfront tools pass the same reserved-name check as deferred tools, so no
upfront tool can shadow a search meta tool.
The collision pass treats a provider tool resolving to either name as a
collision, and collisions keep the SHIPPED semantics: the ATTACH FAILS CLOSED
with an error naming the colliding exposed name (the existing machinery aborts
the session on any exposed-name collision; this spec does not change that —
the fix is the user renaming the provider namespace). The v2 text claiming
per-tool exclusion was wrong about the shipped behavior and is retracted.

## 7. Zero-tool providers get no route

If a provider's resolved callable tool set is empty (all tools policy-disabled
or provider disabled), `desired_session_from_catalog` EXCLUDES it: no route is
opened, so it can never send reverse requests into the session. The reverse
relay's surface is thereby policy-bounded: only providers with at least one
exposed tool hold a route.

### 7.1 Tools not offered

On a provider's route, the gateway adds `tools_not_offered` beside `name`
and `arguments` in each forwarded call body. It is the sorted list of bare
tool names from that provider that the session cannot call. Search mode's
deferred tools are callable, so the list does not include them. If the list
is empty, the member is absent. Its contents follow the live catalog and
the session's policy. Readers can ignore unknown members.

See the [recorded request](../vectors/mcp-tools-not-offered-v1/request.json).

## 8. Trust invariants (restated, load-bearing)

- The facade path takes NO policy from the wire. Hosts and agents cannot widen
  their own surface. Policy-disabled and nonexistent tools are served by ONE
  shared error path.
- Project tier is narrowing-only and controls no model-facing string (§4.2).
- Principal story unchanged: facade binds are `reserved:subc-mcp`; provider
  modules keep their own policy mapping (AFT: forced-restrict, bash-deny).
  Facade policy narrows on top; it never grants.
- Collision handling stays fail-closed; meta-tool names reserved.

## 9. Default-deny for agent-internal modules

The facade ships a built-in constant `FACADE_DEFAULT_DISABLED: &[&str] =
&["magic-context", "llm-runner"]` — modules whose tool surfaces are
agent-internal control planes, not host-facing tools. Semantics and ORDERING
(load-bearing, because the shipped default is allow-by-absence via
`unwrap_or(true)`): the constant is applied as the PRE-MERGE BASELINE — for
these module IDs, absence means `enabled: false` instead of the default-true —
BEFORE the global tier merges. The GLOBAL tier may explicitly enable them
(`"magic-context": { "enabled": true }`); the project tier cannot (§4.2).
This is a facade-local default, not a manifest change — revisit as a manifest
capability flag (`facade_exposable`) if the list grows.

These literal module IDs remain baseline-denied, and only the global tier may enable them; the list is not a census of current deployments.

## 10. Tests (gate)

- Composition: global-only; global harness-section override; project narrows;
  project attempts-to-grant dropped WITH warn; project description-override
  dropped; project namespace dropped; project refresh dropped; null-deletes at
  global tier; null-at-project-tier dropped when it would widen; unknown
  harness name ignored; reserved refresh values rejected with the documented
  error; UNKNOWN FIELDS rejected at every schema level; bool-shorthand and
  object-form overrides both parse; existing configs (bool overrides,
  camelCase defaultEnabled) parse unchanged.
- Stickiness: mid-session config edit does not change served surface
  (`on-attach`); `immediate` recomputes + emits list_changed + just-disabled
  tool fails closed within the triggering request; provider death/rejoin still
  mutates the served list in BOTH modes (liveness exception).
- Search mode: tools/list = exactly the two meta-tools; direct tools/call on a
  resolved name fails with the unknown-tool error; tools_search returns only
  enabled tools, deterministic order; tools_invoke routes a real call over the
  live daemon; disabled/dead/nonexistent are one error path.
- Reservation: provider tool colliding with tools_search/tools_invoke is
  excluded fail-closed with an error log.
- Zero-tool provider: gets no route; sends no reverse requests.
- Default-deny: magic-context absent from surface by default; global-tier
  enable exposes it; project-tier enable does not.
- E2E: real daemon + fake-aft-stub + real shim, both modes, per the existing
  conformance-test pattern.
