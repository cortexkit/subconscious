# subc-config

> [!WARNING]
> **Alpha.** subc-config is in early development and is not yet released for general use.
> Breaking changes will happen between versions, including changes to its settings,
> stored data and interfaces. Pin an exact version if you depend on it.

The shared, published configuration-gate contract. This crate performs no I/O, vault resolution,
network discovery, approval or persistence. The daemon checks the **approved** schema before asking
an admitted module to review. Modules own full JSON Schema draft 2020-12 validation, merge and
cross-field policy; `Schema::review_tuple` is a module-side helper for the shared merge/bound rules,
not a second authoritative daemon merge engine.

## Canonical JSON and digests

`canonical_json` implements RFC 8785: compact JSON, recursive UTF-16 property sorting, JSON string
escaping, and ECMAScript shortest number formatting. Ryu supplies shortest digits; this crate lays
those digits out using the ECMAScript decimal/scientific notation thresholds. Integers are exact
only within **±(2^53−1)**. Non-integers must be finite f64. Other numbers are refused, never clamped.
The restriction applies even to an integral f64. Null can be canonicalized, but is never a layer
value. No `float_roundtrip` or `arbitrary_precision` serde_json feature is enabled by this crate.

Only this Rust code computes configuration digests. Apps and the TypeScript SDK echo the daemon's
full digest; they do not recompute it. `digest` hashes the canonical bytes of:

```json
{"domain":"subc-config/<purpose>","version":1,"value":"the actual JSON value"}
```

The version is `DIGEST_VERSION`. Purpose constants are `PURPOSE_VALUE`, `PURPOSE_SCHEMA`,
`PURPOSE_DECLARATION`, `PURPOSE_REVIEW`, `PURPOSE_APPLY_PLAN`, `PURPOSE_PLAN`, `PURPOSE_CHANGESET`,
`PURPOSE_GENERATION`, and `PURPOSE_SNAPSHOT`. Unknown purposes are refused. `Digest` validates the
complete `sha256:` plus 64 lowercase hex representation. `raw_digest` is plain SHA-256 over exact
file bytes: comments, BOMs, line endings and absent files remain distinct snapshot inputs.

## Schemas and layers

`vocabulary.schema.json` publishes the policy annotation meta-schema, also exported as
`VOCABULARY_META_SCHEMA`. `Schema::new` normalizes local references and use-site policies. Remote,
recursive, unresolved references, conditional/ambiguous policy compositions and nullable types are
refused. `propertyNames` and `not` are refused at the settings node's path unless they occur in an
opaque `x-ck-kind: "json"` schema. Structural objects require `unevaluatedProperties: false`.
Dynamic maps use a constrained `patternProperties` value schema, not arbitrary additional JSON.
Every primitive, replacement array, item and map value needs a description and effective
`x-ck-apply` and `x-ck-layers`.
Except for credential references, these fields need a default or an explicit `x-ck-required`.
An object marked `x-ck-required: false` with no default stays absent until a layer sets it;
that layer starts from the defaults of the object's members.
`true` requires an effective value; `false` with no default leaves the field absent until a layer
sets it. With a default, `false` still uses the default. An absent overlay inherits the lower value;
neither `null` nor an empty array means absent.
Structural policies propagate; children may narrow layers, not widen them.
Apply transitions must agree or increase disruption (live to a deferred transition, or a
transition to daemon restart). `new_sessions` counts as `live` here: either may hold children of
any kind. Of the file layers, only `user` can set process-wide restart fields.

The apply kinds are `live`, `module_restart`, `daemon_restart`, `next_supervision`, `route_rebind`,
`new_sessions`. A `new_sessions` change is delivered at once, exactly like `live`, but the module
applies it only to sessions that start afterwards. Earlier versions refuse it as an unknown kind
and refuse the module's whole declaration, so a module declares `new_sessions` only after the
core it runs under accepts it.

`x-ck-kind: "schedule"` marks a string setting that says when a background task runs.
It is allowed only on a plain `type: "string"` leaf; on any other shape, including a
titled `oneOf`, the declaration is refused as `schema_invalid`. A value is either `""`,
meaning off, or a cron expression read in the computer's local time, with exactly five
fields separated by whitespace: `minute hour day-of-month month day-of-week`. The
bounds are minute 0-59, hour 0-23, day-of-month 1-31, month 1-12 and day-of-week 0-7,
where 0 and 7 both mean Sunday. Each field is a comma-separated list of `*`, `n`,
`a-b`, `*/s`, `a-b/s` or `n/s` (from n up to the field's maximum, every s). Only
numbers are accepted: no seconds field, no `@daily`-style macros and no month or
weekday names. A step of 0, a range that runs from high to low, a number outside its
field's bounds and an empty list item are refused. So is a schedule that names no real
date: when day-of-month is restricted and day-of-week starts with `*`, at least one
chosen day must exist in one of the chosen months, counting 29 February. When both day
fields are restricted, a day matching either one runs, as in standard cron, so
`0 0 31 2 1` runs every Monday in February. A refused value is `value_invalid` with
`RefusalRule::Schedule`, whose `problem` names what is wrong in plain words, such as
"day-of-week must be between 0 and 7", without repeating the value. A default that is
not a valid schedule refuses the declaration. Apps draw the setting as four choices:
Off, Every day at HH:MM, Every week on a chosen day at HH:MM, and Custom, which shows the
raw text. They write plain cron text back.

`x-ck-kind: "model_ref"` marks a single value as a model id. Optional display annotations
let apps present tables and pickers and filter settings by technical level:

- `x-ck-table` is a table id matching `^[a-z][a-z0-9_]{0,39}$`. Maps with the same id
  in one module form a table whose rows are the union of their keys. Each map is a
  separate column with its own settings path, layers and apply class.
- `x-ck-key-kind` names what a map's keys are. Two key kinds are supported:
  - `"model_ref"`: keys are model ids. Apps offer the model catalog picker for new
    keys, without validating keys against a catalog.
  - `"project_ref"`: the map's keys are exact project ids. Such a map lives only in
    the user's own settings file and is never written by a repository's project or
    workspace file. Apps show only the entry for one project, on that project's page.
- `x-ck-path` must be `"folder"` or `"file"` on a string leaf with `x-ck-kind: "path"`.
  It selects the system picker. An array whose string items carry `"folder"` is
  shown as one row per folder.
- `x-ck-ordered: true` marks an array whose item order carries behaviour, such as
  a fallback ladder of models or runners. The Settings form shows reorder controls
  only for such lists. Absent means the order carries no meaning: apps keep the
  stored order when saving and show no reorder controls.
- `x-ck-unit` says what one step of a plain number means, so apps can show
  `600000` with `"ms"` as 10 minutes. It is allowed only on a leaf whose `type` is
  the single string `"integer"` or `"number"` and which has `x-ck-kind: "duration"`
  (units `"ms"`, `"s"`, `"min"`, `"h"`, `"d"`) or `x-ck-kind: "bytes"` (units
  `"bytes"`, `"KiB"`, `"MiB"`, `"GiB"`). A unit from the other kind's set, a string
  or multi-type setting, a group, array or map, a union or one of its branches, and a
  node with titled `oneOf` values are refused. A bytes setting without a unit still
  means bytes.
- `x-ck-level` sets the minimum technical level for showing a setting: `"simple"`,
  `"advanced"`, or `"expert"`, in increasing order. Put it on a named property of
  an object, including a grouping object or a whole array, tagged union, dynamic map,
  or opaque JSON setting. Do not put it at the schema root or inside union branches,
  array item schemas, map value schemas, or opaque JSON subschemas.

`x-ck-table` and `x-ck-key-kind` require a dynamic map (an object with `patternProperties`
and no named `properties`). All columns of a table must have the exact same key pattern
string and the same `x-ck-key-kind`, or all omit the key kind. A map with
`x-ck-key-kind: "project_ref"`, including a table column, also needs an effective
`x-ck-layers` of exactly `["user"]` (declared on the map or inherited from its parent) and
exactly one `patternProperties` pattern, the string `^pj-[0-9a-f]{16}$`. `x-ck-ordered` requires
`type: "array"`, and only the value `true` is admitted: `false` or any other value is
refused, since absence is the only way to say unordered. Invalid values, placements
and conflicting columns are refused as `schema_invalid` at the offending path.
These annotations are display hints only: they do not change value validation, layer merging
(arrays still replace wholesale) or approval semantics
and are never part of review text. Earlier cores refuse the annotations and the module's whole
declaration; use them only once the running core accepts them.

A setting without `x-ck-level` inherits the nearest object group's declared level.
A child may declare the same level or a more technical one, but not a simpler one.
Readers treat a leaf with neither a declaration nor an inherited level as `advanced`,
and treat an unrecognized level as `expert`. An explicitly tagged group hides its
whole subtree below its declared level. An untagged group is visible when at least
one of its settings is visible, as is a section named by `x-ck-section` (section
strings have no level of their own). `config.schema` preserves explicit levels
without filling in inherited or default levels. The schema digest covers the annotations.

`x-ck-inherits` describes a fallback the module already uses when a setting is
absent from every layer. For example, `"x-ck-inherits": "/accounts/strategy"`
on a per-provider strategy tells an editor to show the effective account
strategy when no provider override is set. The hint is preserved in
`config.schema`; it does not fill in `effective` or add a `sources` entry.

Put the hint on a property schema, including a property inside a dynamic
`patternProperties` map, not inside opaque JSON. The property cannot have a
`default`. The target must be an absolute JSON pointer into the same module's
settings, following only fixed `properties`. It cannot be the property itself
or declare its own fallback. The `type`, `enum`, and `x-ck-ordering` members
must match exactly, including their presence and the order of array entries.
For a scalar override without a default, declare `x-ck-required: false` to
allow it to be absent.

`x-ck-fleet: true` allows a named setting, including an entire object, to receive a
fleet-wide value. Only `true` is accepted. Do not mark the root, anonymous item/map
schemas or union branches, a setting inside an already marked object, or anything
that is or contains a credential reference, a node with `x-ck-bound`, a path
(`x-ck-kind: "path"`) or a setting whose `x-ck-layers` leaves out `user`. A required
setting (named in its parent's `required`, or `x-ck-required: true`) can be marked only
with a `default` of its own, and no object above a mark may carry `dependencies`, `dependentRequired`,
`dependentSchemas`, `if`/`then`/`else`, `minProperties`, `maxProperties`, `enum` or
`const`, so a marked setting is valid or invalid on its own. The hint is part of the
schema digest and is otherwise independent of `x-ck-layers`, which lists only file
layers. Older readers refuse the hint, so declare it only once the running core accepts it.

A marked setting is one unit. When a `user`, `workspace` or `project` layer sets anything
at or under it, the `fleet` value is left out for that setting and the local layers merge
over its defaults as if there were no fleet value; otherwise the `fleet` value merges over
the setting's defaults. Fleet and local values are never mixed inside one marked setting.
An empty object or array also counts, even if the defaults hold one: clearing a computer's
last local value keeps the setting its own. Only removing the key from all local layers
returns to the shared value. `Schema::review_fleet_value` checks a fleet value on its own
against its setting, and `Schema::set_pointers_within` lists what a layer sets inside one.

Layers in ascending precedence:

| Layer | Source |
| --- | --- |
| `default` | Schema defaults |
| `fleet` | All computers, for settings marked `x-ck-fleet` |
| `user` | The computer's own settings file |
| `workspace` | A workspace settings file |
| `project` | A project settings file |

There is no agent layer. When building a snapshot, the caller resolves canonical
project and workspace roots, maps registered projects to workspaces, includes a shared
root only once, and enumerates all affected projects. This crate does not look up paths.
`review_tuple` refuses a file with any mistake. For a project's file, call
`Schema::fit_project` first: it leaves out the smallest pieces that don't fit, names each as a
`Misfit`, and returns the rest, which then has to pass `review_tuple`. The result equals the
strict check of the same file without those lines. A project's file can't rely on a limit that
an older version doesn't know.

Re-review **the approved settings for every affected project** when a lower layer
changes, even when the changeset does not edit that project's file.

Layer overlays inherit absent keys and source attribution. Objects/maps deep-merge; `{}` does not
clear them. Arrays replace in order, including `[]`, with complete items and no id-based merge.
Declared item ids must be unique. Outside opaque values, unknown keys and `null` are refused.
A managed field normally has one type, but a nonempty `type` list can combine `string`, `number`,
`integer`, and `boolean`. A higher layer replaces the value and can use a different listed type;
`object`, `array`, and `null` are not permitted in a managed type list. A managed `oneOf` must
either list titled string values (below) or describe tagged object variants. Each variant
must have a unique required const discriminator. The first layer to set a tagged union
may select a different variant and replace the schema default wholesale, or deep-merge into the
default's variant. A lower layer's edits to any field in a variant fix it for higher layers, even
if the lower layer does not set the discriminator explicitly. A variant set by `fleet` never
meets a local layer: a local layer that sets anything in a marked union takes the whole setting.

For a string picker with human-readable labels, declare `type: "string"` and put at least two
titled constants in `oneOf`. Each branch has a unique string `const`, a `title`, and optionally
a string `description`, with no other branch keys. Titles must be trimmed, contain 1–80 Unicode
characters, and have no control characters. The setting still needs its usual description and
policies, and any default must equal one of the constants. For example, with inherited policies:

```json
{
  "type": "string",
  "description": "When to ask before installing a flow.",
  "oneOf": [
    {"const": "allow", "title": "Don't ask"},
    {"const": "ask", "title": "Ask me first"}
  ],
  "default": "ask"
}
```

Layers replace the string just as they would with `enum`. The normalized schema retains the
titles, so changing a title changes the schema digest without changing the allowed values.

Full effective schema and cross-field checks remain mandatory in the module's review reply; the
shared helper's type/enum/range/required checks do not replace a full draft 2020-12 validator.

Declare `"x-ck-kind": "json"` to treat a value as one opaque field. The settings key is still
managed, but the module owns the value's inner keys. The user layer (or fleet for a marked field)
replaces the whole value;
workspace and project writes give `layer_forbidden` at the field. Review diffs likewise report
one field with the whole old and new values. Defaults are allowed and validated. The field itself
cannot be `null`, but nested JSON may contain nulls. Literal `{env:` and `{file:` tokens are still
refused; singleton objects with `env` or `file` keys are ordinary data inside an opaque field.
Outside opaque fields, `{"env": "<string>"}` and `{"file": "<string>"}` are refused as the old
value-reference forms; a lone `env` or `file` key holding a map or list is ordinary data.

An opaque field can omit `type` and other JSON assertions to accept any non-null JSON, or use
constraints such as `"type": ["boolean", "object"]` or a `oneOf` without a discriminator.
Supported assertions include `type`, `enum`, `const`, `oneOf`, `anyOf`, `allOf`, `not`, string
lengths and regex patterns, numeric ranges, object properties, patterns, names, sizes and required
keys, and array items, prefix items, lengths and uniqueness. Boolean subschemas and acyclic local
JSON Pointer `$ref`s are supported. Unsupported keywords refuse the schema at the keyword's path.
Do not put `x-ck-kind`, `x-ck-unit`, `x-ck-bound`, `x-ck-options`, `x-ck-action`, `x-ck-table`,
`x-ck-key-kind`, `x-ck-path`, `x-ck-ordered`, `x-ck-fleet`, or `x-ck-level` inside the opaque
schema. `x-ck-level` and `x-ck-fleet` are allowed on the opaque setting itself; `x-ck-unit` is
refused there too, since an opaque setting is neither a duration nor a byte count.

`x-ck-bound` restricts only workspace and project writes. Each is compared against the effective
value from lower layers, or the schema default if no lower layer supplied a value. An optional
field with no lower value has nothing to compare. The user layer is never checked against the
default. A bound on a field only the user layer can set has no effect. This includes opaque
fields, which normalize any layer list that includes `user` to `["user"]`.

`raise_only` and `lower_only` compare finite numbers; `subset_only` compares arrays as sets of
strings, numbers, or booleans without changing array order. Boolean and enum monotonic bounds
require `x-ck-ordering`: an enum's values from lowest to highest, or exactly `[false,true]` for a
boolean. Scalar type lists need an explicit enum ordering unless all types are numeric. No
lexical order is inferred.
Bounds refuse instead of clamping. Default 5, user 10, project 15 is valid under `raise_only`;
changing user to 20 refuses project 15 with `bound_violated` and the project id until the project
override is removed or corrected.

`x-ck-safety` gives safety presets for a named setting, for example
`"x-ck-safety": {"locked": {"value": true, "line": "Restarting a module asks you"}}`.
It may give any nonempty subset of `open`, `balanced`, `careful`, and `locked`. Omitted levels
do not set the field. A marked setting declares `type`, allows the `user` layer, and has
`x-ck-bound`. Only scalars and arrays of scalars qualify: no `null`, no `x-ck-kind`, no
`prefixItems`. Array `items` must declare a scalar `type`. Neither the setting nor an enclosing
group may declare `x-ck-hidden`.

Each preset has exactly `value` and `line`. The value must pass the setting schema. The line
has 1–80 Unicode scalar values and cannot contain control characters or the invisible and
format characters forbidden in privileged prompts. In the order `open`, `balanced`, `careful`,
`locked`, each preset present must be at least as tight as the earlier ones under `x-ck-bound`.

`x-ck-guards: false` on a setting says that changing it can't let anything do more, reach more,
spend more or send data somewhere else, for example a color or a page size. The daemon then
applies a change of it from the trusted desktop app without a check. `true` means the same as
leaving the word out: the change is confirmed. The word is allowed on a single setting only,
not on a group, a map, a variant or a list's elements. `false` is refused next to `x-ck-bound` or
`x-ck-safety`, on a credential reference, on the kinds `path` and `json`, on a text whose `format`
is an address (`uri`, `hostname`, `ipv4` and so on), and on a list that holds any of these. A
setting that another one names in `x-ck-inherits` can only be `false` if that one is, too.
`Schema::settings_without_classification` lists the settings with none of `x-ck-guards`,
`x-ck-bound` and `x-ck-safety`, so that a module's own test can demand that there are none.

Static enum pickers and closed `x-ck-options` sets reject out-of-set values with `value_invalid`.
Closed dynamic sets are caller-supplied pinned local evidence in `ValidationContext::closed_options`;
missing evidence refuses validation. The daemon remains responsible for dispatching options/actions only through operations declared
read-only in the module manifest pinned to that module's admitted program build, dependency/cache
invalidation, and approval of any side effect. Schema
labels and descriptions are never trusted approval text.

## Credentials and safe records

A credential field has `x-ck-kind: credential_ref` and holds **`{"vault_ref":"<id>"}`**. The id is
opaque, 1–256 bytes of printable ASCII without spaces. This crate checks shape only; a module
resolves the reference through the vault using the daemon's attestation of the caller's module
identity and approved layer/project context. The vault must check that context against the
credential's entitlement rather than trusting a caller-supplied project string. The reference never contains a
secret. Environment/file expansion tokens are refused, never expanded.
Credential fields cannot have defaults. For an optional credential field, an omitted reference
means no credential and the field is left out of effective settings.

Project/workspace references require an entitlement supplied by the validator for the particular
module and project (`ValidationContext::project_credentials`, canonical reference digests). Copying
a user reference into a project does not grant entitlement. Copied user references and an endpoint
override paired with an inherited user credential give `credential_shared`; project-owned
references still require entitlement. Modules declare credential/destination relationships through
`credential_destinations`, not a heuristic based on field names. The caller must populate these
relationships and entitlement evidence when reviewing affected credential fields. Actual vault
entitlement enforcement is a prerequisite to adopting those fields; this crate does not claim to
provide it or support explicit sharing.

Call `Schema::record` **before retaining any submitted value**, including rejected literals. It
retains only the canonical value digest and a `redacted: true` marker at credential paths. Valid
vault-reference ids are redacted too. Unknown keys are redacted conservatively. Refusals contain
only a code, field pointer and project id, never values or schema text. Raw proposal bytes and the
raw `LayerValue` request are ephemeral validation inputs, not history/activity/plan records. Build
`RecordedValue`, `FieldChange` and `Changeset` from this projection; putting raw JSON directly in a
record defeats redaction. The crate does not log submitted values.

## Plans and generations

`Plan` binds base revision, base generation, active-generation vector, daemon incarnation,
`InputVector` and `Changeset`. Input keys identify the complete read set: subc.jsonc, and all layers,
declarations and covered program files for each touched module. Caller snapshot records (and their
digests) must include root/file identities, registry mapping, raw and parsed digests and explicit
absence. `InputState::Absent` is not an empty file. `Plan::check_fresh` compares the base revision
and the saved read set; extra unrelated inputs do not stale a plan. Delivery/proposal/status writes
do not change the base revision. A `plan_stale` refusal carries no replacement digest.

Changesets retain effective old/new values, source changes even for equal values, policy changes,
affected projects, launch manifests and the complete apply plan. These are review records, not
approval authority. `Generation` records serial ids, approved plan/input/declaration digests,
per-module delivery state, active vectors, never-redeliver markers and development provenance.
Generation allocation, commit locking, approval consumption and delivery state transitions belong
to the daemon. Development generations do not move active vectors.

All public structs are non-exhaustive and have constructors; all public enums are non-exhaustive.
Serde names are snake_case. Request structs reject unknown fields; replies and records tolerate
future fields. Constructors and validation helpers do not authorize an apply request.
