# Configuration settings v1 samples

## Module settings reads

These JSON bodies come from the daemon's real channel-0 handlers. The schema
refusal examples come from the daemon's declaration validator. Frame headers
are not included. All module identities, settings and credential references are
invented. The credential reference is a reference, never a secret.

| File | Body |
| --- | --- |
| `modules.request.json` | List settings modules |
| `modules.reply.json` | Built-in daemon settings and a stamped module row before activation |
| `modules.declaration-error.reply.json` | Built-in daemon settings and a healthy module beside a stored declaration that cannot be encoded |
| `modules.view-problems.reply.json`, `watch.view-problems.resync.json` | Earlier daemon: a saved user key absent from the schema refused the file. Kept for older readers. |
| `modules.invalid-value.reply.json`, `watch.invalid-value.resync.json` | A known user setting with a wrong type still refuses the file without reflecting its value. |
| `schema.request.json` | Read the sample module's schema |
| `schema.reply.json` | Normalized admitted schema and digest |
| `schema-empty.reply.json` | A declared module with no settings fields |
| `schema-setup.request.json` | Read the invented setup module's schema |
| `schema-setup.reply.json` | Two sections carrying unchanged `x-ck-setup` annotations |
| `schema-flexible.request.json` | Read the invented module whose fields keep existing shapes |
| `schema-flexible.reply.json` | An opaque `x-ck-kind: json` field (true or an object), a scalar type list, and an optional field with no default |
| `schema-new-sessions.request.json` | Read the invented module whose field applies to new sessions |
| `schema-new-sessions.reply.json` | A `live` schema holding a field declared `x-ck-apply: new_sessions` |
| `schema-display-hints.request.json` | Read the invented module whose schema describes a table and pickers |
| `schema-display-hints.reply.json` | Two per-model columns sharing a table id, a model reference, per-project `maintenance` settings (`x-ck-key-kind: project_ref`), an array of folder paths, an ordered model ladder, and an integer duration whose `x-ck-unit` is `ms` |
| `schema-display-hints-refusals.json` | A declaration refused for an `x-ck-unit` on a duration written as text |
| `schema-setting-levels.request.json` | Read the invented module whose settings have technical levels |
| `schema-setting-levels.reply.json` | A tagged leaf, group, tagged union, and array; one group child inherits the level and the other declares a more technical level |
| `schema-safety-marks.request.json` | Read the built-in daemon schema |
| `schema-safety-marks.reply.json` | The daemon's six marked settings with their level values and lines, and `question_details`, which no level sets |
| `schema-mcp-access.request.json` | Read the MCP stdio adapter's schema |
| `schema-mcp-access.reply.json` | Per-server Access's ordered raising bound and the subset-only selected folder list |
| `schema-titled-values.request.json` | Read a schema with human-readable labels for a closed string setting |
| `schema-titled-values.reply.json` | The `/flow_install/self` setting with a titled `oneOf`, an optional branch description, and its default |
| `schema-schedule.request.json` | Read the invented module whose setting is a schedule |
| `schema-schedule.reply.json` | The `/cleanup` setting marked `x-ck-kind: schedule`, with the cron default `0 3 * * *` (every day at 03:00 local time) |
| `schema-dependencies.request.json` | Read a schema with capability, visibility, platform, hidden-setting, and fleet hints |
| `schema-dependencies.reply.json` | The declared hints, including `x-ck-needs-fleet` on `/archive~1sync`, and the unmet dependencies on a Linux host, including a known provider |
| `schema-inherits.request.json` | Read a schema with a per-provider strategy override |
| `schema-inherits.reply.json` | An `x-ck-inherits` hint inside a provider map pointing to the fixed `/strategy` setting |
| `schema-inherits-refusals.json` | Five declarations refused for a malformed pointer, dynamic target, type mismatch, fallback chain, or conflicting default |
| `schema-fleet.request.json` | Read a schema with a fleet-wide settings group |
| `schema-fleet.reply.json` | A named group carrying `x-ck-fleet: true` |
| `schema-fleet-refusals.json` | Declarations refused for a false mark, a nested mark, or a path on this computer below a mark |
| `show-dependencies.request.json` | Read the hinted module's effective settings |
| `show-dependencies.reply.json` | Unmet group and choice requirements with no known provider, a setting that names Message Bus as its provider, and a Windows-only setting on Linux; effective values remain intact |
| `show-dependencies-satisfied.request.json` | Read the same settings on a Windows host where a configured module provides the requested capabilities |
| `show-dependencies-satisfied.reply.json` | No `dependencies` member: the configured provider need not be running, and the fleet hint is for apps to evaluate |
| `show.request.json` | Read the complete approved settings |
| `show.reply.json` | Effective settings, sources and default/user documents |
| `show.file-error.reply.json` | Approved settings retained alongside an invalid user-file diagnostic |
| `show-default.request.json` | Read through the default layer |
| `show-default.reply.json` | Defaults and their sources |
| `show-map-keys.request.json` | Read a project's merged map settings |
| `show-map-keys.reply.json` | Per-key sources from default, user and project, including escaped keys and defaults inside an optional group |
| `watch.request.json` | Watch only the sample module |
| `watch.resync.json` | Initial complete replacement state |
| `watch.declaration-error.resync.json` | Initial state with a declaration diagnostic on just the affected row |
| `watch.change.json` | Activation changed the row's fields |
| `watch.file-error.json` | A settled user-file failure without ending the watch |
| `pending-capture-plan.json` | Capture plan (`config.plan` with no edits) for the drifted sample module; its digest is the `pending_plan` below |
| `pending-capture-modules.request.json` | List modules while the capture plan is pending |
| `pending-capture-modules.reply.json` | Sample-reader row carries `pending_plan` equal to the capture digest with `pending_proposal` status |
| `pending-capture-show.request.json` | Show the sample module while the capture plan is pending |
| `pending-capture-show.reply.json` | `pending_plan` equal to the capture digest |
| `pending-capture-watch.request.json` | Watch the sample module while the capture plan is pending |
| `pending-capture-watch.resync.json` | Resync row carries `pending_plan` equal to the capture digest |
| `pending-edit-plan.json` | User edit plan for the same module; its `apply_plan` carries `edit_plan` |
| `pending-edit-modules.request.json` | List modules while only the edit plan is pending |
| `pending-edit-modules.reply.json` | No `pending_plan`: an edit plan never marks module rows |
| `pending-edit-show.request.json` | Show the sample module while only the edit plan is pending |
| `pending-edit-show.reply.json` | No `pending_plan` |
| `pending-both-modules.request.json` | List modules while a capture and an edit plan are both pending |
| `pending-both-modules.reply.json` | Row still names only the capture digest |
| `pending-both-show.request.json` | Show the sample module while both plans are pending |
| `pending-both-show.reply.json` | Still names only the capture digest |
| `SHA256SUMS` | SHA-256 of every JSON sample in this directory |

These pending markers are the user-layer form: `pending_plan` is per module
with no `project_id`. Project tuples carry their own per-tuple `pending_plan`
(`crates/subc-daemon/src/config_gate/settings_projects.rs`): only a capture
plan (no edits, hence no `apply_plan.edit_plan`) ever sets it, the newest plan
wins, and a capture and an edit plan never share a digest.

## Settings after an update

With settings approval on, module `a` was updated to version 1.4.0. The update
brought two new settings, another built-in value for `/interval`, and a lower
maximum for `/threads`. The user's settings file has `/threads: 32`, which the
person approved, and a line for the new `/proxy`, which nobody approved.

| File | Body |
| --- | --- |
| `show-update.reply.json` | The `config.show` reply with all of its `notes` |
| `show-update.new.reply.json` | The same reply with only the notes about new settings |
| `show-update.kept.reply.json` | Only the value from before that stays, with `source` `earlier_version` and the value that 1.4.0 suggests. `sources` says `default` |
| `show-update.replaced.reply.json` | Only the value that 1.4.0 doesn't accept any more, with the one from before in `previous` |
| `show-update.waiting.reply.json` | Only the line in the user's file that isn't used before it's approved |
| `status-update.reply.json` | `config.status` with the same settings in `setting_notes`, without the new ones |
| `history-update.generation.json` | The parts of the generation in `config.history` that name what the update brought |

The members are optional. A reader that doesn't know them reads the rest as
before. Regenerate with:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- samples_of_an_updates_settings_match
```

## Approving one module's changed program

Each file has a `request` and its `reply`. All programs, names and paths are
invented.

| File | Body |
| --- | --- |
| `plan-program.changed.json` | `config.plan_program` for a module with two programs. One was replaced by a file that isn't a release, so `program_changes` has one row, with the release that was approved in `old` |
| `plan-program.new-file.json` | The module now starts a file in another folder: one row has no `old`, the other no `new` |
| `plan-program.nothing-to-approve.error.json` | The files are the approved ones |

Regenerate with:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- program_and_approval_samples_match_real_handler_bytes
```

## Safety level reads and plans

| File | Body |
| --- | --- |
| `safety-levels.request.json` | Read the computed levels for the daemon and two modules |
| `safety-levels.reply.json` | Stamped settings that match Balanced, with per-entry `matched_levels` |
| `safety-levels-directions.reply.json` | The same reply with directions on preset cells, including a loosening Open choice and a tightening Locked choice |
| `safety-question.request.json` | Read the safety question |
| `safety-question.reply.json` | The unanswered safety question and card copy with ordered headline keys |
| `safety-question-defaults.reply.json` | The same reply with the default preset and the ordered protections that hold at every level |
| `safety-asked.request.json` | Record that the safety question has been answered |
| `safety-asked.reply.json` | The daemon now has an answer marker |
| `plan-level-stamped.json` | One Locked plan spanning three user files, with the level recorded in its digest-bound `apply_plan` |
| `plan-level-all-stamped.json` | One Locked plan with changed values and matching defaults written down |
| `plan-level-all-stamped-partial-refusal.json` | One applicable Locked plan and a separate refusal-only entry for the module that refuses review |
| `plan-level-all-stamped-only-refusals.json` | Only the refusal entry: the other settings already match Locked and are written down |
| `plan-level-all-only-written.json` | A Balanced plan that writes down matching defaults without changing any values |
| `plan-level-all-unstamped.json` | Separate Locked plans for each user file, including a file that only writes down a matching default |
| `plan-level-unstamped.json` | Three Locked plans in entry order, each editing one user file |
| `plan-level-empty.json` | No plans after the settings already match Locked |

The level-plan samples replace temporary paths with `/config` and normalize
captured input fingerprints before computing the resulting plan digests.

## Settings watch

The watch emits StreamData bodies. A resync may arrive at any time, including
when modules are added or removed or the stamp changes; it replaces all state.
Reopening a watch always begins with another full resync.

The setup schema groups journal reads and archive writes into separate features.
Its recommendations are root-relative field values for the wizard to propose,
not daemon defaults: the journal's `read` default remains false even though its
recommended value is true. An empty recommendation object is valid.

`file_error: {code, message}` is an optional fact separate from status. Watch
events expose a matching failure only after the save-settling grace, and omit
the member on recovery. A stamped show reply keeps its approved values and
reports the file failure immediately. Unstamped show calls with no valid live
view keep the file's refusal instead of inventing effective values or defaults.

An invalid stored declaration can be reported in the affected row's `status`
and `status_reason` fields. Readers must tolerate unfamiliar status strings.
The list and watch still include healthy rows. New declarations with an
unrepresentable number are refused at admission.

Regenerate with:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_settings_vectors_match_real_handler_bytes
```

Without `UPDATE_GOLDEN`, the same test compares every read sample and its checksum
row byte for byte, leaving the plan samples' rows intact. JSON keys are sorted before pretty-printing, with one trailing LF,
independent of Cargo feature unification. The directory is marked `-text` so
Git never rewrites those bytes on Windows.

## Edit plans and pending plan operations

The `plan-*.json` and `apply-*.json` samples pair channel-0 request and response bodies from the
daemon's real configuration handlers. Frame headers are not included. The
examples use an invented `demo` module and settings. The module reviewer is a
fixed test reply; the daemon still checks its fields against the admitted schema
and immutable baseline. No module process is started.

- `plan-edit.json`: a user edit request and its view without refusals.
- `plan-edit-field-directions.json`: three edits with `tightens`, `unknown` and
  `loosens` in the view's `field_directions` array. The rows mirror the identity
  and order of the changed fields without altering the digest-bound plan.
- `plan-field-texts.json`: a plan with one changed setting of each kind, in words
  in `field_texts`, with `field_directions` beside it. One value is a saved key,
  one setting is an entry of a map, one belongs to a project, and two have the
  same title. The project inherits the user's changes; the sample leaves out
  those repeated rows. The last row has a path that no schema knows. It was put
  into the plan for this sample, because the daemon refuses such a value.
- `consent-request-field-texts.json`: the whole `consent/v1` request for the
  same plan, as Connected Devices gets it for the phone card. `field_directions`
  and `field_texts` have one row for every change, in the plan's order.
  The other plan samples are older than `field_texts` and don't show it.
- `presence-setting-questions.json`: the system question for a changed value,
  with a checked part's title, with `question_details`, and without a checked part.
- `edit-note.request.json`: `config.edit_note` from the Agent Foundational Toolkit. A worker of an agent
  ran a command while the module's user file changed.
  `edit-note.reply.json` is the answer for a watched file, and
  `edit-note.not-recorded.reply.json` for another one.
- `plan-authors.json`: `config.plan_get` for changes in three files. Two agents
  changed the user file. The first of them changed the workspace's file after somebody
  whom no note names, so that row has `others`. Nobody told about `daemon.jsonc`.
- `consent-request-authors.json`: the whole `consent/v1` request for the same plan,
  with the same `authors` and `field_authors`.
- `plan-service-file-authors.json`: an agent changed `subc.jsonc` and a person
  `daemon.jsonc`. The first isn't in the plan's `fields`, so its author is named by
  `service_file_authors` alone. The request for a phone card has no names then.
  Regenerate the samples of this and the three points before with
  `UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- --test-threads=1 plan_authors`.
- `waiting-change-by-agent.jsonl`: three exchanges in order, one per line. The
  app sees a change waiting in `config.status`, requests a `config.plan`, and
  reads it again by digest with `config.plan_get`. Both plan views name the
  author and the reason recorded by `config.edit_note`.
- `project-settings-card.request.json`: the whole `consent/v1` request for the card of a
  project whose own settings file an agent changed, as a surface gets it that keeps cards.
  `answers` and `note` say in words what the two answers do, and `note_code` says the
  same as `note` for an app with words of its own. The answers are
  `project-settings-card.approved.reply.json` and
  `project-settings-card.declined.reply.json`. After `declined` the service writes nothing
  into the project. `project-settings-card.withdrawal.json` is the `CANCEL` frame that
  takes the card away: it has no body, and its `correlation` is that of the request's frame
  (12 is an example). Regenerate them with
  `UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- --test-threads=1 project_card_samples`.
- `plan-edit-new-sessions.json`: a user edit with a `new_sessions` field and a
  `live` module transition that waits for neither a next start nor a daemon restart.
- `plan-edit-titled-values.json`: set `/flow_install/self` to `"allow"`, recording
  a single scalar field change from `"ask"`.
- `plan-edit-opaque-json-first.json`: set `/preview_rules` at the user layer
  for the first time, recording one row from the default empty array to the
  whole one-rule array.
- `plan-edit-opaque-json-amount.json`: change only the rule's `amount_nanos`,
  recording the whole old and new user arrays in one row at `/preview_rules`.
  Both edits set the entire opaque JSON value, not an array item.
- `plan-edit-opaque-json-no-default.json`: first set of optional `/budget/rules`
  in an empty user file, recording one row from a default `null` to the whole
  one-rule user array. Neither the parent nor its defaulted sibling gets a row.
- `plan-edit-tightening-only.json`: a stamped user edit that only tightens a
  `raise_only` bound (`/limit` from `1` to `4`), reporting `tightening_only: true`
  outside the approval digest. `plan-edit.json` shows the non-tightening case:
  the same unstamped shape omits the flag.
- `plan-get-tightening-only.json`: the same tightening view retrieved by digest,
  still carrying `tightening_only: true`.
- `plan-edit-tightening-map-entry.json`: a stamped user edit adding `/limits/tools`
  to a `patternProperties` map marked `x-ck-absent: "loosest"`. The missing limit
  is recorded as `null` on the old side, and the view reports `tightening_only: true`.
- `plan-refused.json`: an edit refused by the schema, retained in the view. Such
  a plan cannot be applied. Clients read the keyed rows at `view.refusals`, which
  is absent when empty; the digest-bound plan also retains `edit_refusals` so the
  daemon can reject an apply of a refused plan.
- `plan-refused-titled-values.json`: refuse a string outside the titled set for
  `/flow_install/self`, identifying the allowed values in the refusal.
- `plan-refused-schedule.json`: refuse the schedule `0 3 * * 8` for `/cleanup`.
  The refusal row carries `value_invalid`, the pointer, and the plain-words
  problem: `must be a valid schedule: day-of-week must be between 0 and 7`.
- `plan-waiting-module.json`: `config.plan` for the changed files of two modules
  while one of them is off. The plan has only the running module's change.
  `waiting_modules` names the other one with its files, the reason and a sentence.
- `plan-nothing-to-approve.json`: the same when only the module that is off has a
  changed file. `nothing_to_approve` is true, and the service keeps no plan.
  Show the sentences and offer no approval.
- `plan-get.json`: the identical pending view, retrieved by digest.
- `plan-discard.json`: dropping that pending plan without applying it.
- `plan-base-changed.json`: `config_changed_since_review` because a touched
  module's base generation no longer matches.
- `apply-unstamped.json`: apply a reviewed digest immediately on an unstamped
  install, at generation zero, without an operator prompt.
- `apply-changed.json`: `config_changed_since_review` because the user file
  changed after review. The reviewed digest is the same as in `plan-edit.json`.
- `settings-card-open.json`: status names the open daemon-filed card by digest,
  with the corresponding `config.plan_get` view. An oversized pending change
  instead has `pending_settings_card_reason: "too many changes for the phone card"`.
  If no approving device can receive the card, the reason is
  `"no approving device to send the card to"`. If only this computer may approve the
  change, or the card is too large for the surface, it is
  `"approve this change in Alfonso on this computer"`. The daemon never opens an OS prompt on its own.
  `settings-card-not-sent.json` has each reason with its
  `pending_settings_card_code`, as both members stand in `status`. Treat an unknown
  code like a missing one and show the reason.
  The view can carry `settings_first_changed_ms` and `settings_last_changed_ms`;
  a reader must not need them.
- `apply-waiting.json`: `config.apply` from a process of a module while settings
  approval is on. The change stands in the settings file and waits for the card.
  Never show it as applied: there is no `generation`.
- `unstamp-person-only.json`: `config.unstamp` from such a process, refused with
  `person_only` before anything is shown to the person. `config.rollback`
  gets the same refusal, and so does an apply of a plan that turns settings
  approval on or off or goes back to earlier settings.
- `unstamp-app-not-released.json`: the same request from an Alfonso that isn't a
  released one. `detail.reason` says so, and the message says what helps.
- `workspace-settings-card.json`: a plan view projection illustrating a single
  workspace file with separate field effects for two inheriting projects.
  `view.settings_file_change` is display-only; consent sees the digest-bound plan,
  not the label or file grouping.
- `revert-success.json`: restore a pending capture's approved files and close
  the card, with one `files` row per restored file. `revert-changed.json`
  refuses to replace a newer edit and lists file outcomes in `detail.files`.
  `revert-unknown.json` shows the refusal for an absent or applied digest, with
  no file outcomes.

There is no stamped-apply sample: the sample setup has no supervisor to reconcile
approved configuration, so a stamped apply answers `supervisor_reconcile_unavailable`. A successful stamped
apply waits for the operator's confirmation prompt; desktop callers should allow
the operator response budget (290 seconds) in addition to the control-call timeout.

The handler output contains machine-specific capture metadata. The test replaces
the scratch-root prefix in paths and encoded input keys with `/home/example`,
sets Unix device/inode decimal strings to `1`, and replaces the following hashes
with `sha256:` followed by 64 `a` characters:

- `state.digest`: the captured input's fingerprint, including file identity and
  modification time;
- `expected.digest`: the file fingerprint that an atomic write-back must match;
- hashes in `input_vector`: the combined fingerprints of a module's inputs;
- hashes in `reviewed_programs`: the identities of the programs that reviewed
  the configuration.

These hashes depend on the temporary files created by the test. The daemon
incarnation becomes `example-daemon`.
Content digests, schemas, settings, field rows, refusal rows, and write-back
intent shapes are not normalized. The test recomputes the full plan digest using
the real digest function after normalization, and uses that same digest for the
get and discard request samples. JSON object keys are sorted for consistency
across workspace feature combinations.

Regenerate on Linux from the repository root, then review the diff:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_plan_vectors_match_real_handler_bytes
```

Without `UPDATE_GOLDEN`, the test compares every plan/apply sample and its rows in
`SHA256SUMS` byte for byte, leaving other settings samples' checksum rows intact.
To check the checksums separately, run `sha256sum --check SHA256SUMS` in this
directory. Git preserves the sample bytes on every platform.

## Workspace and project settings

These samples use the daemon's `config.settings.projects/v1` capability, with
invented projects `A`, `B`, and `C` and workspace `W`. Replies come from the
channel-0 handlers and watch/delivery workers. Most samples pair `request` and
`reply`; watch bodies and the `config.changed` push are standalone.

| File | Body |
| --- | --- |
| `project-show.json` | Full approved tuple with user, workspace and project documents and the winning source. |
| `project-show-default.json`, `project-show-user.json`, `project-show-workspace.json` | The same tuple at its three inclusive cutoffs. |
| `project-watch.request.json`, `project-watch.resync.json` | Opt in with `projects: true`; the first resync has the user row followed by project rows. |
| `project-watch.change.json` | A project's bound violation reports the project file and path on that tuple only. |
| `project-watch.drop.resync.json` | A replacement snapshot after a project leaves the registry, retaining the remaining project's workspace-file error. |
| `project-plan-edit.json`, `project-apply-unstamped.json` | Edit one workspace file and apply its reviewed digest at generation zero. |
| `project-plan-edit-project.json` | On a stamped daemon, set `/limit` in project `A`: one project field row and one `write` approval targeting its project file. |
| `project-plan-edit-project-remove.json` | On a stamped daemon, remove project `A`'s `/limit` override: the field returns to its default and the approval is still a `write`. |
| `project-plan-capture.json` | Review the healthy project tuple; an unavailable root is a `skipped` notice, not a blocking `refusals` row. |
| `project-plan-root-refusals.json` | Blocking `layer_symlink`, `layer_not_regular`, `layer_hardlinked`, `layer_too_large`, `layer_root_invalid` and `layer_root_ambiguous` rows. |
| `project-plan-apply-kind.json`, `project-plan-credentials.json` | Blocking `project_apply_kind_unsupported` and `credential_layer_unsupported` field rows. |
| `project-plan-unknown-workspace.json`, `project-plan-workspace-mismatch.json` | `ERROR` bodies for a missing workspace and conflicting IDs. |
| `project-plan-edit-spans-files.json` | `edit_spans_files` when an unstamped plan would write two files. |
| `project-plan-config-unavailable.json`, `project-plan-registry-unavailable.json` | `config_unavailable` for an unavailable edit root, and `project_registry_unavailable` for an enumeration outage. |
| `project-show-unknown-project.json` | `unknown_project` for an ID that is neither stored nor registered. |
| `project-changed.json`, `project-get-pending.json`, `project-applied.json` | Discovery, a pending delivery with a project-specific attempt, and its ACK. |
| `project-get-fallback.json`, `project-get-unstamped.json` | Stamped layerless fallback and fresh unstamped delivery; neither has an attempt. |
| `project-status-root-io.json` | `config.status` while one root job is past its deadline; idle status omits `root_io`. |
| `project-status-file-errors.json` | On an unstamped daemon (its settings store has no approval key yet, so settings apply without approval), `config.status` reports a refused project file immediately, without waiting for confirmation on a second poll. |
| `project-status-workspace-file-error.json` | `config.status` reports the same workspace file path for two projects when the workspace sets a user-only field. |
| `project-get-left-out.json` | `config.get` for a project whose file has a wrong value for a limit and a setting that this version doesn't know: `left_out` names both, and the project layer's `bytes` and `digest` are the rest of the file. |
| `project-show-left-out.json` | `config.show` for the same project: `notes` names both lines, one with `warning`, and `layers` has the file as it is. |
| `project-status-left-out.json` | `config.status` on the same unstamped daemon: the notes are in `setting_notes`, and there is no `file_errors`. |
| `user-show-unknown.json`, `user-status-unknown.json` | An unknown user setting has a `layer: "user"` note and no scope ID. Its value is absent. |
| `workspace-show-unknown.json`, `workspace-status-unknown.json` | An unknown workspace setting has a `layer: "workspace"` note and `workspace_id`, and appears once in status even when two projects read the file. |

The legacy watch test compares raw resync bodies before and after adding
project layers. On the same layered state, legacy subscribers get no project
events while opted-in subscribers see project changes and a resync on drop.
The existing user-only wire samples and their checksum rows are unchanged.
Valid workspace and project targets are served; this capability does not emit
`layer_not_served`.

For the project samples, paths under the fixture's scratch directories become
`/home/example` and `/home/example/repos`. As with the user plan samples, the
daemon incarnation and file identities are normalized. Registry and edit
witness digests and project approval digests depend on those paths and
identities; their hashes are normalized too. Layer content hashes and patch
preconditions based on file bytes are preserved. The test then recomputes
the normalized plan digest and uses it in the matching apply sample. The project
status samples start with no environment overrides; the settings-card sample
starts with `INVOCATION_ID` present to exercise how status reports it by name.

Regenerate on Linux from the repository root. Run the writers serially because
they update the same checksum manifest:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- \
  project_settings_vectors_match_real_handler_bytes \
  project_settings_watch_projects_isolate_validation_and_resync_on_drop \
  project_settings_status_reports_fresh_file_errors_without_owner_lock \
  project_settings_status_attributes_forbidden_workspace_field \
  left_out_lines_are_named_by_show_and_status_with_a_warning_for_a_limit \
  left_out_only_the_module_gets_the_value_of_an_unknown_user_setting \
  left_out_an_unknown_workspace_setting_is_named_once_with_the_workspace_id \
  --test-threads=1
```

## Fleet settings

These bodies come from the daemon's fleet settings code: the record builder
behind `config.plan` for a `fleet` edit, the decision behind
`config.fleet_deliver`, the replies to `config.show`, `config.fleet_status`
and `config.fleet_renew`, and the daemon's module-facing `config.get` and
`config.review` operations. Records are signed with fixed P-256 test keys, whose
signatures are deterministic, at a fixed time. The planned record's id and time
and those of the renewed records are fixed too; the daemon draws random ids and
uses the current time. The record's `issuer` is `subc`, the guard that enforces settings. Fleet ids and
the modules named in the records' subjects are invented. A sample with
`held_records` was answered while the daemon already held those records for
the subject.

| File | Body |
| --- | --- |
| `fleet-plan.json` | A fleet edit on a marked setting and the unsigned record to sign, chained to the held first generation |
| `fleet-deliver-applied.json` | A valid setting signed by a registered device: `applied` |
| `fleet-deliver-stale-generation.json` | A first-generation record after the second holds the subject: `superseded` |
| `fleet-deliver-removed-signer.json` | A record issued before its device key was removed: `refused` with `signer_removed` |
| `fleet-deliver-unmarked-subject.json` | A record for a setting the schema doesn't mark: `refused` with `not_fleet_setting` |
| `fleet-deliver-module-missing.json` | A record for a module that isn't installed: `waiting` with `guard_unavailable`, kept for a later install |
| `fleet-deliver-overridden.json` | A valid setting that this computer's user settings also set: `applied_overridden` |
| `fleet-deliver-clear.json` | A second-generation `{"clear": true}` record: `applied`, and the fleet value is removed |
| `fleet-layer.get.reply.json` | A `config.get` reply after the module acknowledges the generation with a delivered fleet limit |
| `fleet-layer.review.request.json` | A `config.review` request for a local edit to the same limit, with the held fleet snapshot first and the candidate user layer second |
| `fleet-show.json` | Effective settings with the `fleet` layer document and a `fleet` source |
| `fleet-show-through-fleet.json` | `config.show` through `fleet`: an applied fleet value and defaults in a marked object, without the local settings layer |
| `fleet-show-through-fleet-default.json` | `config.show` through `fleet`: a marked setting with no applied fleet value falls back to `default` even though the user set it locally |
| `fleet-status.json` | The held and pending records for a subject, with state and fleet-records digests of their canonical JSON bytes (RFC 8785) |
| `fleet-renew.json` | Two values whose key was removed, as unsigned records for a new key. `reply` has `next`, `next_reply` has the rest, and `empty_reply` answers a key that signed nothing here. A real reply holds up to 64 records; this one was cut after one |

The module-facing samples replace the temporary configuration directory in
user paths with `/home/example`. The fleet snapshot has canonical sorted-key
JSON bytes and no `path` or `proposal_id` in either message.

Regenerate these samples on Linux from the repository root:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- fleet_deliver_vectors_match_the_samples fleet_plan_vector_matches_the_sample
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_show_through_fleet
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_fleet_show_and_status_vectors_match_the_samples
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_fleet_renew_vector_matches_the_sample
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_fleet_layer_vectors_match_real_handler_bytes
(cd vectors/config-settings-v1 && export LC_ALL=C && sha256sum *.json > SHA256SUMS)
```

### Local overrides of spend limits

The sample module `demo` has a `/spend_limits` group with no default of its own
and no `x-ck-fleet` mark on the group. Each of its eight children has its own
`x-ck-fleet: true` mark and is a separate fleet unit: `overall`,
`alfonso_default`, `alfonso`, `project`, `sign_in`, `at_limit`, `when_unreachable`,
and `media`. The three maps (`alfonso`, `project`, `sign_in`) each default to
`{}`. The `media` array has no default. Each unit has a held fleet record.

For each `fleet-map-<case>` below, `-plan.json` has the app's `config.plan` edits,
the plan reply, and `user_file_after_apply`, a JSON string containing the exact
UTF-8 settings file bytes after applying that plan. The file text is sample
metadata, not part of the handler reply. `-show.json` reads the result;
`-show-through-fleet.json` previews the same held fleet values without the user
layer; `-status.json` shows which of those held records are locally overridden.

| Case | What the person did and what the replies show |
| --- | --- |
| `a-absent` | Removed the local group. The plan restores the shared project entry. The user file has no `spend_limits` key, all eight records apply, and the project leaves read `fleet`. |
| `b-populated` | Set a project map with one entry, `team`. The plan changes its amount and period from the fleet values to local values. `/spend_limits/project/team/amount` and `/spend_limits/project/team/period` read `user` and are listed in the project's `overridden` array. The siblings still read `fleet`. |
| `c-clear-project` | Cleared the last local limit by setting `/spend_limits/project` to `{}`. The plan removes the entry's two values and leaves an empty map. The user file retains the `project` key, `/spend_limits/project` reads `user`, and `overridden` lists that exact pointer. The fleet project value does **not** come back. |
| `d-clear-with-sibling` | Made the same edit with a local `alfonso` entry already set. The plan clears only the project entry. `/spend_limits/project` still reads `user` and is in the project's `overridden` array; `/spend_limits/alfonso/a1/amount` and `/spend_limits/alfonso/a1/period` also read `user` and are in the sibling's own `overridden` array. |
| `e-use-shared` | Chose to use the shared project limit by removing `/spend_limits/project`, rather than setting it to `{}`. The plan restores the shared entry. The file still contains `"spend_limits": {}`, but the project key is gone: its leaves read `fleet` and its record is `applied` again. |
| `f-empty-parent` | Saved just an empty `spend_limits` group. The plan writes the group with no effective field changes. None of the eight fleet keys is present in the file, so all eight fleet records apply, just as when the group itself is missing. |
| `g-empty-media` | Set `/spend_limits/media` to `[]`. The plan replaces the fleet array with an empty one. `/spend_limits/media` reads `user` and is listed in `overridden`. The other seven units still read `fleet`. |
| `j-shared-to-empty` | Set `/spend_limits/project` to `{}` with no prior local limits. The plan reports `fleet` to `default` for the map and its two team leaves. The user file holds the empty map, `/spend_limits/project` reads `user`, and the project record is `applied_overridden`. |
| `k-first-copy-same-values` | Copied the shared project map locally without changing either value. The plan reports both team leaves as changes from `fleet` to `user` with equal old and new values. The user file holds the copy, both leaves read `user`, and the project record is `applied_overridden`. |

An absent local `project` key has no source entry at `/spend_limits/project`:
with a held value, the two effective leaves `/spend_limits/project/team/amount`
and `/spend_limits/project/team/period` each read `fleet`. When a saved empty
project map wins, there are no project leaf entries, just
`/spend_limits/project: user`. The fleet preview always shows the two fleet
project leaves, even in the empty-map cases. The other map leaves in the fleet
preview are `/spend_limits/alfonso/a1/amount`, `/spend_limits/alfonso/a1/period`,
`/spend_limits/sign_in/s1/amount`, and `/spend_limits/sign_in/s1/period`; each
reads `fleet`. The remaining units, `/spend_limits/overall`,
`/spend_limits/alfonso_default`, `/spend_limits/at_limit`,
`/spend_limits/when_unreachable`, and `/spend_limits/media`, each have a `fleet`
source at the unit pointer in that preview.

The clear-project and shared-to-empty plans record the empty map with
`new_source: "default"` in their reviewed field changes. `config.show.sources`
adds display attribution for the saved empty object, so it reports `user` at
`/spend_limits/project`.

A second `demo` schema marks `day_usd` and `month_usd` under both `overall` and
`alfonso_default` separately, for ten fleet units. Neither parent is marked or
has a default. In `fleet-split-h-day-here`, only `overall.day_usd` is saved
locally: it reads `user` and its record is `applied_overridden`, while
`overall.month_usd` still reads `fleet` and its record is `applied`. The
through-fleet preview shows both shared amounts. In
`fleet-split-i-day-back-to-shared`, removing the local daily key leaves
`{"spend_limits":{"overall":{}}}` in the user file. The daily limit reads
`fleet` again, with all ten records `applied`.

A third `demo` schema keeps only the four split dollar limits, each optional,
with no default and `x-ck-bound: "lower_only"`. The `fleet-bound-<case>` sets
each contain `-plan.json`, `-show.json`, `-show-through-fleet.json` and
`-status.json`. For fleet edits the plan reply is the unsigned record, not a
local plan view. The test signs the record and delivers it before taking the
other readings.

| Case | What the person did and what the replies show |
| --- | --- |
| `h-fleet-lower` | Lowered the shared daily limit from 100 to 75. The signed record applies. |
| `i-fleet-raise` | Raised the shared daily limit from 75 to 125. The signed record applies despite the bound. |
| `j-local-lower` | Set a first local daily limit of 100 against the shared 125. Adding the local key keeps the usual approval; the plan does not report `tightening_only`. |
| `j2-local-lower-existing` | Lowered the existing local daily limit from 100 to 80. The plan reports `tightening_only: true`. |
| `k-local-raise` | Raised the local daily limit from 80 to 150, above the shared 125. The plan does not report `tightening_only`. |

In all three local cases the daily limit reads `user` and the held record is
`applied_overridden`; the preview through `fleet` still shows 125.

The plans use the same path and file-fingerprint normalization as the other
edit plans above. Regenerate on Linux from the repository root:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_fleet_map_override_vectors_match_real_handler_bytes
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_fleet_map_first_override_vectors_match_real_handler_bytes
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_fleet_split_override_vectors_match_real_handler_bytes
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_fleet_bound_vectors_match_real_handler_bytes
(cd vectors/config-settings-v1 && LC_ALL=C sha256sum *.json > SHA256SUMS)
```

Without `UPDATE_GOLDEN`, each recorder compares its samples byte for byte.
