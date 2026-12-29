# Changelog

## 0.2.21

- No change in behaviour: its dependencies are newer.

## 0.2.20

- `Schema::fit_local_layer` leaves out undeclared settings in user and workspace files before the usual validation. Project fitting still leaves out a wider range of mistakes.

## 0.2.19

- Tests only: the time that a file of one MiB may take in a debug build on a busy computer.

## 0.2.18

- Add the schema word `x-ck-guards`. `false` on a setting says that changing it can't let anything do more, reach more, spend more or send data somewhere else; `true` means the same as leaving the word out. `false` is refused next to `x-ck-bound` or `x-ck-safety`, on a credential reference, on the kinds `path` and `json`, on a text whose `format` is an address, on a list that holds any of these, and on a setting that another one inherits from unless that one is `false` as well. The word belongs to one setting, so a group, a map, a variant and a list's elements can't have it. A service that doesn't know the word refuses the whole schema: see "Settings that never ask" in `docs/control-plane.md` for the version a module has to require.
- Add `ApprovalChannel::StandardInstallation` (`standard_installation`) for a generation that turned Settings protection on without a question, because nothing on the computer differed from what `ck setup` installs. An older reader sees `unrecognized`.
- Add `FieldDirection::Ordinary` (`ordinary`): on an approval card, a changed setting that its approved declaration names as one that can't let anything do more. An older reader sees `unknown`.
- Add `Schema::is_ordinary` and `Schema::without_ordinary_changes`, which say what of a change is left to look at, and `Schema::settings_without_classification`, which lists the settings that have none of the three words, for a module's own test.

## 0.2.17

- Add `Schema::fit_project`: what of a project's settings file this version of a module can use. The smallest piece that doesn't fit is left out (`Misfit`, with its path, `MisfitKind` and the `Refusal`), and `ProjectFit::document` is the rest, which still has to pass `review_tuple`. All other checks of a file are as strict as before.
- A list with `uniqueItems`, a list whose entries have ids, a `subset_only` bound and the merge of maps with many entries take time in proportion to the file. A file of one MiB could need minutes.
- `parse_layer` now returns `LayerParseError::DuplicateKeys` when a file has repeated keys instead of `InvalidJson`. Its display message names the first five repeated keys' JSON Pointers in the order they repeat with the line of each second occurrence in the file, says how many more there are, and says to keep one. It never includes setting values; valid files, `InvalidJson` for non-duplicate syntax errors and `NonCanonical` are unchanged.
- Add texts that say a changed setting in words. `value_text` turns one value into words with its schema ("On", "30 min", "4 GB", "Every day at 03:00", "3 entries", "not set"), and never shows a credential. `setting_names` gives settings their readable names, with the section before two that would read the same. `field_texts` makes the rows of a plan (`ConfigFieldText`) from its `ChangedSetting`s.
- `ConfigFieldDirection` and `FieldDirection`: the rows of an approval card in `subc-protocol`, with the same form as those in `subc_control::config`.

## 0.2.16

- Add `Schema::carrying` and `CarriedSettings`: a new schema that keeps built-in values from before an update and leaves out lines of settings files that it refuses. `Schema::changes_since` says which settings are new and which have another built-in value, `Schema::setting_places` and `setting_path` map settings to their place in the schema, and `Schema::without_ignored` returns a file without the lines left out.
- `plan_member` knows `setting_notes` (`Bookkeeping`), which only generations of a release have.

## 0.2.15

- Add `ApprovalChannel::Release` (`release`) for a generation that the service recorded itself because a module's program is a CortexKit release from the signed list. No setting changes in such a generation.

## 0.2.14

- Add `plan_member` and `PlanMember` (`Bookkeeping`, `Shown`, `Refusal`), so that an approval card can tell what to do with each top-level member of `plan.changeset.apply_plan`. An unknown name returns `None`, and a card then offers only declining. `review` as a whole is `Shown`.

## 0.2.13

- A `schedule` setting that holds only white space now reads as off, like `""`, matching how white space around a cron expression is already allowed. A number too large for a 32-bit unsigned integer (for example the step in `*/4294967296`) is now refused as `value_invalid` ("has a number too large to use") instead of being read as the largest such number, so every value accepted here parses the same way in a module's scheduler.

## 0.2.12

- Admit the `x-ck-unit` settings display hint, which says what one step of a plain number means so the Settings app can show `600000` with `"ms"` as 10 minutes. It is allowed only on a leaf whose `type` is the single string `"integer"` or `"number"`: with `x-ck-kind: "duration"` the unit is one of `"ms"`, `"s"`, `"min"`, `"h"`, `"d"`, and with `x-ck-kind: "bytes"` one of `"bytes"`, `"KiB"`, `"MiB"`, `"GiB"` (a bytes setting without a unit still means bytes). A unit from the other kind's set, any other kind or no kind, a string or multi-type setting, a group, array or map, a union or one of its branches, a node with titled `oneOf` values, and an opaque JSON setting or any node inside one are refused as `schema_invalid` at the offending path. Value validation, layer merging, approval semantics and review text don't change; the schema digest covers the hint like the other annotations. Schemas that don't use it keep their digests.
- `ApprovalChannel::OsPrompt`'s human description is "Verify it's you" instead of "OS prompt". The serialized value stays `os_prompt`.

## 0.2.11

- Add the `x-ck-kind` value `schedule` for a string setting that holds when a background task runs. A value is `""` (off) or a five-field cron expression in local time (`minute hour day-of-month month day-of-week`) using numbers only, with `*`, `n`, `a-b`, `*/s`, `a-b/s` and `n/s` pieces in comma-separated lists. Values the scheduler can't run are refused as `value_invalid` with the new `RefusalRule::Schedule { problem }`, which names the problem in plain words without repeating the value; this includes a day of the month that never falls in the chosen months, such as 31 February. A declaration is refused when the kind is on anything but a plain `type: "string"` leaf, or when its default is not a valid schedule. Schemas that don't use the kind keep their digests.

## 0.2.10

- Add the `x-ck-key-kind` value `project_ref`: the map's keys are exact project ids, and the map lives only in the user's own settings file. A declaration is refused unless the map is a dynamic map whose effective `x-ck-layers` is exactly `["user"]` (declared or inherited) and whose only `patternProperties` pattern is `^pj-[0-9a-f]{16}$`. Table columns may use it under the same rules.

## 0.2.9

- Add `parse_layer` so modules can read settings bytes the same way as the daemon: comments and trailing commas are allowed, but duplicate keys, invalid UTF-8 and numbers that cannot be represented losslessly are rejected.

## 0.2.8

- Allow directional bounds (`x-ck-bound`) on or under fleet-marked settings. Fleet values are still validated without comparing them to a previous value.

## 0.2.7

- Treat any local value at or under a fleet-marked setting as an override, including empty objects and arrays. Remove the local key to use the fleet value again.

## 0.2.6

- Add a settings preview of defaults with the applied fleet document overlaid, without requiring values supplied only by local layers.

## 0.2.5

- Fleet values merge as one unit per marked setting. When a user, workspace or
  project layer sets anything at or under a setting marked `x-ck-fleet`, the
  fleet value is left out of the tuple for that setting and the local layers
  merge over its defaults; otherwise the fleet value merges over the setting's
  defaults. Fleet and local values are never mixed inside one marked setting.
- `Schema::review_fleet_value` checks a fleet value on its own: the setting's
  defaults with the value merged over them must be valid for the setting.
  `Schema::fleet_settings` lists the marked settings, and
  `Schema::set_pointers_within` and `Schema::sets_within` say what a layer
  document sets inside one. An empty object counts as setting something unless
  the object always exists: an empty map entry or an optional object without a
  default is created by the merge.
- A declaration is refused when it marks a setting under an object with
  `dependencies`, `dependentRequired`, `dependentSchemas`, `if`/`then`/`else`,
  `minProperties`, `maxProperties`, `enum` or `const`, so a marked setting's
  validity never depends on a sibling; when it marks a path
  (`x-ck-kind: "path"`) or a setting whose `x-ck-layers` leaves out `user`, on
  or below the mark; or when it marks a required
  setting (named in its parent's `required`, or `x-ck-required: true`) that has
  no `default` of its own, so clearing a fleet value can't leave the settings
  invalid.
- A tagged-union variant chosen by the fleet layer no longer gets special
  treatment in the merge: the one-unit rule means no local layer ever edits a
  setting whose value came from the fleet.
- Add `ApprovalChannel::FleetRecord` (`fleet_record`) for a settings generation
  created by applying a verified fleet setting record. Older readers decode it as
  `Unrecognized`.

## 0.2.4

- Tests only: cover default-layer sources when a layer creates an optional
  object, including an independently optional nested object. No runtime change.

## 0.2.3

- Add the `fleet` layer between defaults and local user settings. Fleet values
  are accepted only at named settings opted in with `x-ck-fleet: true`.

## 0.2.2

- Validate and preserve `x-ck-inherits`, a display hint for settings that fall
  back to another setting in the module. Effective values and sources are
  unchanged. Deploy a daemon that reads this keyword before any module declares
  it; older daemons refuse unknown `x-ck-*` keywords.

## 0.2.1

- Accept `x-ck-absent: "loosest"` on managed object schemas. Adding a key to
  a marked object counts as tightening; removing a key or widening an existing
  value does not. Layer merging is unchanged.

## 0.2.0

- Validate and preserve `x-ck-safety` hints for user-layer safety presets.
- `ApprovalChannel` is now non-exhaustive. It can record a settings change
  that skipped the check by policy and decode unknown channels as `Unrecognized`.

## 0.1.24

- Validate and preserve `x-ck-needs-fleet: true` on named settings and groups
  without changing which values are valid.

## 0.1.23

- Validate and preserve the `x-ck-requires`, `x-ck-shown-when`,
  `x-ck-platforms`, and `x-ck-hidden` hints without changing value validation.

## 0.1.22

- Share bound comparison with the configuration approval gate. Generations can
  carry an optional `presence_skipped` reason without changing the approval channel.

## 0.1.21

- Attribute newly materialized object members to their schema defaults unless
  a layer supplies their values.

## 0.1.20

- Admit `x-ck-level` on named settings and object groups. Refuse levels below
  a declared ancestor's and preserve the declared levels for settings readers.

## 0.1.19

- Accept a string `oneOf` of titled constants as a scalar setting. Preserve the
  titles in the normalized schema and validate values against the declared constants.

## 0.1.18

- Check Settings headings for fields in collection entries defined by `oneOf`,
  `anyOf`, or `allOf`, without including map keys or array indices.
- Accept a tagged union's own Settings heading or a heading below it. Its
  branch fields can have headings but don't need one each.

## 0.1.17

- Require one Settings heading for a tagged union and count keys shared by untagged alternatives only once.

## 0.1.16

- Admit the `x-ck-ordered` settings display hint: `true` on a `type: "array"`
  setting marks item order as behaviour (for example a fallback ladder), so the
  Settings form shows reorder controls only for such lists. It changes neither
  value validation nor layer merging.

## 0.1.15

- Admit `x-ck-table`, `x-ck-key-kind` and `x-ck-path` settings display hints for
  grouped map editors, model key pickers and file or folder pickers.

## 0.1.14

- Add `settings_coverage` to check a module page's Settings headings against its
  schema, using index-free keys for fields in arrays and maps.

## 0.1.13

- Add the `new_sessions` apply kind (`ApplyKind::NewSessions`): a change is
  delivered at once like `live`, but the module applies it only to sessions
  that start afterwards. Like `live`, a `new_sessions` node may hold children of
  any apply kind, and a `live` node may hold `new_sessions` children.

## 0.1.12

- Expose the vault references named by credential fields in an approved effective settings value.

## 0.1.11

- Name the schema rule a refused value broke in the new `Refusal::rule` field
  (`RefusalRule`: type, const, enum, length, pattern, numeric bounds, list
  rules, undeclared and required keys, references, credentials, variants and
  inheritance bounds), with the bound or allowed values the schema declares
  and never the refused value. The field is not serialized, so a serialized
  `Refusal` is unchanged. `Refusal::new` leaves it empty; `with_rule` sets it.

## 0.1.10

- Refuse `propertyNames` and `not` on ordinary settings nodes instead of silently ignoring them.
  Opaque JSON schemas still support both keywords.

## 0.1.9

- Reuse compiled schema patterns across validation and property lookup.

## 0.1.8

- Add settings-view source attribution for effective empty objects without changing tuple review.

## 0.1.7

- Expose `child_schema` so callers can use the same property and pattern lookup as validation.

## 0.1.6

- Apply `x-ck-bound` only to workspace and project writes, not to user settings.
  Bounds have no effect on user-only fields, including opaque JSON fields.

## 0.1.5

- Add `Schema::review_tuple_attributed` to identify the layer refused during
  review. Leave the existing `Schema::review_tuple` API and refusal format intact.

## 0.1.4

- Refuse only the old value-reference shapes `{"env": "<string>"}` and `{"file": "<string>"}`.
  An object whose single `env` or `file` key holds a map or list, such as a declared map of
  shell environment variables, is ordinary data.
- An optional object (`x-ck-required: false`) with no default stays absent until a layer sets
  it, instead of being built from its members' defaults and failing its own required members.
  The first layer that sets it starts from those member defaults.

## 0.1.3

- Allow scalar type lists at managed fields and user-only opaque JSON fields.
  Opaque values replace atomically and use their declared JSON constraints.
- Allow leaves marked `x-ck-required: false` to omit a default and remain absent until set.

## 0.1.2

- Let the first settings layer choose a tagged-union variant even when the
  schema supplies a default, while keeping the variant fixed for higher layers.
- Allow optional credential references with no default; omit absent references
  from effective settings and refuse schemas that declare a credential default.

## 0.1.1

- Admit `x-ck-setup` on top-level settings sections, validating unique feature ids,
  root-relative recommended values and credential-free targets without applying
  recommendations as defaults.

## 0.1.0

- First release of shared configuration schemas, layer and bound validation,
  credential redaction, canonical JSON and domain-separated digests. Module
  authors can use these types to declare configuration and review immutable
  changes without handling resolved secrets.
- Provide approval, generation, delivery and rollback records for the approved
  configuration store. Approval channels distinguish verified desktop review,
  interactive OS confirmation, phone consent and unapproved development
  placements; a recorded proposal is not an approval.
- The configuration gate ships with the stamp off. Unstamped installs behave as
  before; applications must explicitly enable stamping before treating the
  approved store as configuration authority.
