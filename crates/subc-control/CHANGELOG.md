# Changelog

## 0.52.48

- Add typed `app.open` page requests and the `app.show_watch` control stream. Omit the new `show` member from legacy requests and replies.

## 0.52.47

- `WAITING_FOR_VAULT`, the notice of a restore that waits for the Credential Vault.

## 0.52.46

- `app.open` can request `after_exit` and report that the running copy will be reopened after it exits.

## 0.52.45

- `computer.read` no longer sends the legacy `accepted` member. The public Rust field is unchanged; read `approvals` from the JSON for current services.

## 0.52.44

- A restore to-do row can carry the part's own instructions for what to do next.
- Computer snapshots show when a remote update approval was signed.
- Restore reports and status can carry a part's own sentence explaining a refusal.

## 0.52.43

- `supervisor.list` can report the running and waiting-to-restart versions, the component that ships a module, and the answering daemon's CortexKit release.
- Update run records can list which parts ran well before an update and don't at its end.
- Wire types for the portable `computer.read` snapshot, `computer.watch` events, `computer.notes` release notes, and progress during a running update.

## 0.52.42

- `SupervisorHealthReport::answered` puts a fresh `supervisor.health_probe` answer in the place of the cached one.

## 0.52.41

- Client wire types for `approver.start_anew`.

## 0.52.40

- Update reports carry optional dated Markdown for each release and links to a shared Core notes row: `UpgradeCheckRow::changelog()` and `changelog_in()`.

## 0.52.39

- On a computer whose place another one took, the sentence points to that other computer, no longer to `ck machine`: the way back is still closed.
- `ConfigStatus.pending_settings_card_code`: why changed settings wait without a card, as a code.
- `ApproverRow.state` can be `removed`.
- Add the client wire types for `approver.list` and `approver.decide`.

## 0.52.38

- Updates report whether they can be stopped and recognize `stopped` as an update result.

## 0.52.37

- Catalog entries include a module's accepted tool capability tags when present.

## 0.52.36

- `supervisor.stop_for_update` accepts `end_helpers` on services that advertise `stop-ends-helpers/v1`, and reports whether the carried container was proven empty or there was none.
- `supervisor.list` can say what a module is waiting for and how much time is left before restart. `supervisor.drain_now` shortens that wait without starting another restart.

## 0.52.35

- A note about an unused setting can name a user or workspace file instead of a project. Workspace notes carry `workspace_id`; neither kind carries `project_id`.
- The words of `permission.status` say what they mean. `not_requested` means that no permission was seen, for whatever reason.

## 0.52.34

- Configuration status can report how many approval keys are taken and how many are waiting.

## 0.52.33

- Asks for subc-protocol 0.40.24.

## 0.52.32

- Name the `needs_sign_in` machine state and `computer_needs_sign_in` stop reason. Readers still accept state words they do not recognize.

## 0.52.31

- Add `restore.backup_seen` and `restore.computers_seen`, with which the modules tell the service which backup was read and which computers the account has.
- In the unreleased restore protocol, `restore.drive` takes a worker secret and journal length (`RestoreDriveRequest::with_worker`); `restore.done` also acknowledges the length (`RestoreDoneRequest::with_journal_rows`). The published types stay as they are: read `restore.status` and the event of `restore.watch` as `RestoreStatusNow` to learn whether an update is blocked and when the previous undoable run was confirmed, and `restore.drive` as `RestoreDriveAnswer` to learn that the record is lost.
- Add typed `restore.source` requests and replies for the source computer and account effects of one backup.

## 0.52.30

- Add typed `machine-copy/v1` operations and optional computer facts for `server.describe` and module registration, without changing the existing control enums or registration body.
- Add restore-run control requests, status and watch snapshots, and to-do rows. `RestoreNext` is what the driver of a run does now, and every opened step has a number that `RestoreDoneRequest` names.
- `restore.begin` and `restore.next` return `copied_computer` or `replaced_computer` while the computer is held. `machine.replaced` rejects `at_ms = u64::MAX` with `invalid_control_body`, so a later choice to use this computer again can have a higher timestamp.

## 0.52.29

- `WITHOUT_A_QUESTION_HERE` names the part's page in Alfonso, which can ask for a change of its settings, and no longer a page that doesn't list waiting files.

## 0.52.28

- Expose a module's optional causes in cached and fresh supervisor health replies without changing the existing response variants.

## 0.52.27

- Add `config.plan_level_all` and the display-only `level_written` plan member, without changing `config.plan_level`.
- The `policy_root` module and the `PolicyRoot`, `PolicyRootSet` and `PolicyRootRecover` variants of `ClientControlRequest` and `ClientControlResponse` are marked deprecated. The daemon removed these operations and `ck policy-root`; permissions come from shared permission records now. The types and constants stay and keep their old wire shape, and the daemon answers these operations like unknown ones, so nobody has to do anything about old messages or records.

## 0.52.26

- `config::WITHOUT_A_QUESTION_HERE`: what helps a person if this computer can't ask about a whole change of the settings.
- `operator_prompt::NOT_AUTHENTICATED`, a `detail.reason` of `operator_declined`: the question ended without the right password. `refusal_sentence` has the words for it.
- `config::APP_NOT_RELEASED`, a `detail.reason` of `person_only`: the Alfonso that asks isn't a released one, so it can't turn Settings protection on or off.
- `CatalogListRequest`, the whole request of `catalog.list`, with the new optional `provides`: only the modules that declare this capability.
- No change in behaviour: the documentation of `SupervisorStopForUpdateRequest` says that the module now stops as in a restart.
- `ConfigPlanView` has the optional members `authors`, `field_authors` and `service_file_authors`: which agents changed the settings files of a plan, for each change and for `subc.jsonc`, and whether somebody else changed them, too. For display only, and outside the plan digest. `config.plan_get` can name an agent that the first reply didn't know yet.

## 0.52.25

- `ConfigStatus` has `waiting_project_files`: a `ConfigWaitingProjectFile` for each settings file of a project that doesn't say what was approved for it. `pending_proposals` counts them together as one change.

## 0.52.24

- `operator_prompt::refusal_sentence` has a sentence for `provider_stuck`: an earlier "Verify it's you" question is still open on the screen, and the person has to cancel it there.

## 0.52.23

- A new code in `stopped`, `start_waits`: the service has put a module's start off for more than about ten seconds and keeps trying. `message` names the reason. It isn't a refusal, so the module's `state` stays what it is.
- Add `HubUnreachableReason`: why this computer isn't connected to the person's main computer, read from the word that the Message Bus and Connected Devices send, and the one sentence for each reason.
- `ConfigPlanView` has `waiting_modules`: a `ConfigWaitingModule` for each module that isn't running and whose changed settings files the plan leaves out, with its name, why it doesn't run, the files and one sentence for a person. `nothing_to_approve` is true when nothing else has changed. The service keeps no such plan, so it can't be applied. Both are for display and outside the digest. A service before 0.74.1 has neither.

## 0.52.22

- Add `StoppedReason::store_unreadable()`: the one sentence for a service that can't read its approved settings.
- Add `config.fleet_renew` (`ConfigControlRequest::FleetRenew`, `ConfigControlResponse::FleetRenew`): the shared values that one device key signed and that apply on this computer, each as a `ConfigFleetRenewal` with an unsigned record for a new key. A service before 0.73.3 answers `unknown_control_op`.

## 0.52.21

- The sentence for an account without a password names the second step, too: `ck setup operator-prompt`.
- Add `ConfigApplyWaiting`, the reply to `config.apply` for a change that waits for the person's approval: `applied` is false, `waiting` is true, and `message` says it in finished sentences. It has no `generation`, so a reader that doesn't know it refuses it and never takes the change for applied. `ConfigControlResponse::ApplyWaiting` encodes it.
- Add the refusal code `PERSON_ONLY` (`person_only`): a process of a module can't turn settings protection on or off or go back to earlier settings.
- `ConfigPlanView` has the optional members `settings_first_changed_ms` and `settings_last_changed_ms`: when the service saw the first and the last change that `settings_file_change` names. For display only, and outside the plan digest.

## 0.52.20

- Add `PermissionSetupResolveReply::app_path()`: the folder of the app around the program, read from `path`, or `None` for a plain program file. The reply itself has no new member. Its `path` is always the regular file, with links resolved.

## 0.52.19

- `DaemonPrepareUpgradeRequest` has the optional member `release` (`as_release`, `is_release`): the candidate is a published CortexKit release, and the service checks that instead of asking the person. Send it only to a service whose `server.describe` lists `release-upgrade/v1` (`RELEASE_UPGRADE_CAPABILITY`), because an older one ignores the member.
- Add the refusal `UPGRADE_RELEASE_REFUSED` (`upgrade_release_refused`) with its reasons in `release_refusals`.

## 0.52.18

- `ConfigSettingNote` has the optional members `layer` and `warning`, and the codes `unknown`, `invalid`, `not_allowed` and `more`: which pieces of a project's settings file aren't used, in `config.show` for a project and in `config.status`. The last has them with settings approval off, too.
- `ConfigPlanView` has `field_texts`: for every changed setting a `ConfigFieldText` with the module's name, the setting's title and both values in words. It is for display and outside the digest. Empty means that the texts were not computed.
- A `config::ConfigFieldDirection` converts into the type of the same name in `subc-config`, which a module's approval card carries.
- Add the optional member `CatalogEntry.hooks` and `CatalogEntry::with_hooks`: what a module declares that it does in chats. `ModuleHooks::entries` returns an error for a declaration that can't be read; don't treat such a module as one that declared nothing. Entries without the member have the same bytes as before.

## 0.52.17

- Add `config.plan_program` (`ConfigControlRequest::PlanProgram`, `ConfigControlResponse::PlanProgram`): a plan that approves the program files of one module as they are now, and nothing else.
- `ConfigPlanView` has `programs`, a `ConfigProgram` for every program file that turning settings approval on approves, and `program_changes`, the files that a `config.plan_program` plan replaces. A row has the file's path, size and checksum, its `origin` (a release, a development build or other), the version of a release, and who signed it. Both members are for display and outside the digest.
- `ConfigStatus` has `approval` (`ConfigApproval`): whether settings approval is on, since when, and how a person confirmed that.
- `ConfigPlanView` has `standard`, `not_standard` (`ConfigDifference`) and `safety_level` in a plan that turns Settings protection on: whether the computer holds exactly what `ck setup` installs, and what differs. `config.apply` of a plan with `standard: true` needs no check.
- `ConfigPlanView` has `module_set` (`ConfigModuleSet`) for a plan that only adds, repairs or removes modules. "Verify it's you" at the computer can approve it.
- `FieldDirection` has `Ordinary` (`ordinary`): the approved declaration says that the setting protects nothing. Older readers see `unknown`.

## 0.52.16

- Add the `app.open` refusal codes `APP_NO_DESKTOP` (`app_no_desktop`) and `APP_ENDED_AT_START` (`app_ended_at_start`), both on Linux only.
- `config.show` replies have the optional member `notes` (read them as `ConfigShowReply`), and `ConfigStatus` has `setting_notes` by module: what a module's update means for its settings. Each `ConfigSettingNote` has a code from `setting_note_codes` and a finished sentence. For a value that stays from an earlier version, `source` is `earlier_version` and `suggested` is the new built-in value; `sources` says `default` there, as before.
- Add `config.program_check`: the request `ConfigControlRequest::ProgramCheck` names the new program files of modules, and the reply says for each module whether a start with them would be admitted, or gives the `StoppedReason` that the refused start would have.

## 0.52.15

- Add `StoppedReason`, a code and a finished sentence that say why a module isn't running. `SupervisorEntry` and `SupervisorHealthReport` carry it as the optional member `stopped`. The codes are in `stopped_codes`, among them `needs_approval`, `older_version`, `withdrawn_version` and `release_list_missing`; a reader that doesn't know one shows the sentence.
- `ConfigStatus` has the new member `waiting_programs`: the modules whose program file the service won't start as it is now, each with the same code and sentence. `pending_proposals` counts them too.

## 0.52.14

- Add `operator_prompt::ACCOUNT_WITHOUT_PASSWORD` (`account_without_password`), the reason of a refused "Verify it's you" question when the account has no password, and its sentence `ACCOUNT_WITHOUT_PASSWORD_REFUSAL`. `refusal_sentence` knows it.

## 0.52.13

- `ROOT_USER_REFUSAL` now calls the daemon the CortexKit service when it explains why confirmation can't run as root.
- Add `AppPlaceReason::AppNeedsNewerSystem` (`app_needs_newer_system`): a new version of the app was not installed because the computer's Linux is too old for it. `UpdateRun::reason` has the same value when that was the only update.

## 0.52.12

- Add `UpdateRun`, one run of `ck upgrade` with its state, result, reason and error. The upgrade check report carries the newest one as the optional member `apply` (`UpgradeCheckReport::apply`), and `UpdatesStatus::new` repeats it in its own `apply`, which was always null before.
- Add `operator_prompt::NOT_CONFIRMED`, the words for a "Verify it's you" question that nobody confirmed.
- Add `RunningImageEvidence::linux_spawn_inode` (method `linux_spawn_inode`, device and inode) for a Linux program that hides its file: it names the file that the service recorded when it started that process. Every published reader decodes it as unknown and keeps its fields.

## 0.52.11

- `server.describe` has the new optional member `operator_prompt` (`operator_prompt::OperatorPrompt`): whether "Verify it's you" can be asked on the daemon's computer, and a finished sentence that says what to do if it can't. Read it with `operator_prompt::ServerDescribeReply`; the variant `ClientControlResponse::ServerDescribe` stays as it was.

## 0.52.10

- Add `AppPlaceReport` (`ck.app.place/v1`), the answer of `ck app place-waiting --json`, and `AppPlacement`, the last result of putting a new version of the app in place. Its `reason` says why a version still waits, also `app_state_unknown` when nobody can tell whether the app runs.
- The upgrade check report carries that result as the optional member `app_placement` (`UpgradeCheckReport::app_placement`), and `UpdatesStatus::new` repeats it in its own `app_placement`, which was always null before.
- Add the `app.open` refusal code `app_updating` (`APP_UPDATING`): a new version of the app is being put in place, and the same call works a moment later.

## 0.52.9

- Add `CatalogListReply`, the whole `catalog.list` reply with the new `catalog_complete` member. For a module that isn't listed, `Some(true)` means that it isn't set up on this computer, `Some(false)` that the service is still adding or removing modules, so ask again, and `None` that the service is older and doesn't say. The type stands beside `ClientControlResponse::CatalogList`, which keeps its fields and ignores the member, so existing code compiles unchanged.

## 0.52.8

- `connection.describe` can say when the daemon has not finished checking the caller's identity.
- Add optional `expected_cdhash` to `AppTrustRequest`, its builder, and the `app-trust-expected-cdhash/v1` capability name. Requests without the member keep their existing bytes.

## 0.52.7

- Add standalone channel-zero bodies and op names for `daemon.prepare_upgrade` and `daemon.commit_upgrade`. Send them only on a Direct connection to a daemon that advertises both. The prepare reply carries a connection-bound attempt id and a host-monotonic expiry; the commit reply is an `exec_started` receipt, not completion. The exhaustive control enums and `daemon.upgrade_in_place` wire contract are unchanged.
- Use `invalid_control_body` for malformed staged bodies and `upgrade_not_prepared` when a commit has no matching usable approval. On a well-formed commit rejection, `detail.attempt_id` names the submitted attempt, not any other approval.
- Add standalone bodies for the five `permission.setup_*` control operations and the `permission.status` management call. They refuse unknown and repeated fields. Existing control enums and `route.open` decoding are unchanged.

## 0.52.6

- Add wire bodies for `operator.review_watch` and `operator.review_answer`, review operation and capability names, and the `already_watching` refusal code.
- Add `AppConfirmAction::ApproveReview` for a paired computer's local presence check and an optional `connection.describe.operator_review` capability object. Existing app actions and connection replies without that object keep their wire shape.

## 0.52.5

- Add `SupervisorStopForUpdateRequest { module_id, within_ms }` (op `supervisor.stop_for_update`, `ops::SUPERVISOR_STOP_FOR_UPDATE`, `SupervisorStopForUpdateRequest::OP`) and its reply `SupervisorStopForUpdateReply { module_id, applied, until_ms }`, standalone bodies outside the exhaustive control enums. The op stops a module as `supervisor.set_enabled` with `enabled: false` does and holds an update window: until it ends, a refused `route.open` to the module reports `expected_back: true` with `reason: "updating"` and `until_ms`. `within_ms` defaults to `STOP_FOR_UPDATE_DEFAULT_WITHIN_MS` (10 minutes); 0 or more than `STOP_FOR_UPDATE_MAX_WITHIN_MS` (30 minutes) is refused `invalid_params`. Send it only to a daemon that lists the op in `server.describe` `subc_ops`.
- Add optional `SupervisorEntry::update_hold_until_ms` (with `with_update_hold_until_ms`) and the same value on `SupervisorHealthReport` (`with_update_hold_until_ms`, `update_hold_until_ms()`): when a module stopped for an update is due back. Absent values are skipped, so existing replies keep their bytes.

## 0.52.4

- Let supervisor health and list replies carry what the daemon observes, including why calls are not working and the module's own report when it differs. Observed reply counts name callers that saw errors and measure the usual error share outside the current reply window.

## 0.52.3

- Add the shared `ck.upgrade.check/v1` report type and wire bodies for `updates.status` and `updates.watch`. Reports require explicit nulls and retain unknown fields and codes.

## 0.52.2

- Require subc-protocol 0.40.4 (Windows app launch bodies).

## 0.52.1

- Add `AppConfirmAction::ScreenReader` and an optional `AppConfirmReply::window_ms`. Other confirmation replies keep their existing bytes.

## 0.52.0

- Add `ConfigThrough::Fleet` (`"fleet"` on the wire) to preview defaults plus the applied fleet layer without local settings. `ConfigThrough` is now non-exhaustive; downstream matches need a wildcard arm.
- Add optional `record_digest` to held and pending `config.fleet_status` records so clients can look them up by their fleet-records digest.

## 0.51.2

- Add optional `CatalogEntry.configured_enabled` and its builder. It reports the settings-file enabled value independently of runtime stops, decodes as `None` when older daemons omit it, and preserves legacy bytes when unset.

## 0.51.1

- Add fleet settings to the settings wire: `ConfigFleetPlan`, the reply to a
  `config.plan` edit on the `fleet` layer (decode it with
  `ConfigFleetPlan::from_reply`, since it shares the `config.plan` op), and
  `config.fleet_status` with `ConfigFleetSubject` rows. A subject's optional
  `pending` (`ConfigFleetPending`) names a newer record this computer keeps
  but couldn't take yet.

## 0.51.0

- Carry saved settings view diagnostics in `config.modules` and `config.watch`.
- **Breaking for Rust crate users:** `ConfigWatchEvent::Change` adds a `problems` field. Exhaustive field matches must include `problems` or use `..`. The JSON change is additive; existing wire readers ignore the new optional members.

## 0.50.2

- Add `AppConfirmAction::ApproveGrant` with typed targets for this computer, every computer, or a fixed list specified by name or by count.

## 0.50.1

- Add `CatalogEntry::is_present()`: true for `running`, `starting` and `restarting` (and for older daemons that send no `state`). A starting or restarting entry carries no attestation marks; keep those from the module's last running entry.

## 0.50.0

- Add `AppConfirmAction::ApproveForComputer`. The action enum is no longer `Copy` because the new variant owns strings. The `delete_account` request wire format is unchanged.

## 0.49.4

- Read the safety question's optional default and invariant rules, per-setting directions in safety level previews, and per-field directions in config plan views. The signed plan format is unchanged.

## 0.49.3

- Add standalone `app.confirm` request and reply types for confirming account deletion through local presence.

## 0.49.2

- Read the optional Linux app refusal reason in `connection.describe` without changing the existing operator-app stamp. Add checksum entries, untrust selectors, and an optional launch check for Windows and Linux app trust; macOS keeps its code-directory hash wire shape.

## 0.49.1

- Add `config.safety_question` and `config.safety_asked` to read the safety
  question's card copy and to read and record the per-user answer state.

## 0.49.0

- Add wire types for `config.safety_levels`, `config.plan_level`, and
  `supervisor.authorize_module_control`, plus optional `CatalogEntry.routine_operations`.
- Breaking: the re-exported `ApprovalChannel` is non-exhaustive and accepts
  `no_check_by_setting`. Unknown channels in history and approval records
  decode as `Unrecognized` and serialize as `unrecognized`.

## 0.48.2

- Read optional `CatalogEntry.state` without discarding unknown values.
  `is_running()` is true for `running` or an absent state on older daemons.

## 0.48.1

- Settings dependency rows can list known CortexKit providers in the optional
  `provided_by` field.

## 0.48.0

- Add wire types for `supervisor.processes`, `supervisor.logs`, and `supervisor.logs_subscribe`.
- Breaking: `ClientControlRequest` and `ClientControlResponse` gain variants for
  those reads, so exhaustive matches must handle them.
- Read optional settings dependency facts in `config.schema` and `config.show` replies.
- Breaking: `ConfigControlResponse::Schema` and `::Show` gain a `dependencies`
  field, so code that builds or fully matches those variants must name it.

## 0.47.6

- Config plan views can report `tightening_only: true`. Config status and
  retained history can report an optional `presence_skipped` reason.

## 0.47.5

- Add the `route-open-expect-target/v1` capability and optional
  `RouteOpenRequestExt::expect_target` field for pinning a catalog target.

## 0.47.4

- Read the module's own optional name on `CatalogEntry.module_name`.

## 0.47.3

- Read an optional Lucide icon name on `CatalogEntry`.

## 0.47.2

- Expose management operation titles, groups, and dependencies on `CatalogEntry`
  without changing entries from manifests that omit the new maps.

## 0.47.1

- Add optional `ConfigFileError::pointer` for the setting at fault, distinct
  from the absolute file `path`.

## 0.47.0

- Add optional `summary` to `SupervisorHealthEntry` (`supervisor.health`) and
  to the `supervisor.health_probe` reply, omitted when absent. Add
  `SupervisorHealthStatus::plain_line` and `SupervisorHealthEntry::readable_line`
  for the fixed health line shown when a module sent no summary.

## 0.46.0

- Expose effective provider declarations on filtered catalog reads and their
  digest on spawn-bound entries and serving spawn `route.open` targets.
  Mirror `hosts_third_party_code` on catalog entries. Older replies still decode.

## 0.45.0

- Add optional `disk` status to `server.describe` and a shared low-space rule.
  Older daemon replies still decode without `disk`. Rust constructors and
  exhaustive matches for `ServerDescribe` must account for the new field.

## 0.44.1

- Define `app.trust`, `app.trusted`, and `app.untrust`, and add an optional
  `dev_build` diagnostic to `connection.describe`, including an `unavailable`
  status when the daemon cannot read its trusted-build store.

## 0.44.0

- Report live module-entry changes in rescan replies, and the answering
  daemon’s PID and suspend-inclusive uptime in `server.describe`.

## 0.43.1

- Add optional `waiting_for_previous_detail` to supervisor listing and module
  provenance entries, without changing replies for modules that are not held.

## 0.43.0

- Add optional `accepting_drain` to `supervisor.list` entries, keeping `state: "draining"` during both drain phases.

## 0.42.10

- Add an `unstamped` boolean to settings plan views without changing the plan digest.

## 0.42.9

- Define the `daemon.upgrade_in_place` operator request and its error codes.
  Require subc-protocol 0.37.9.

## 0.42.8

- Add typed `config.revert` bodies, pending settings card status, and a
  display-only grouping of files on daemon-filed plan views.

## 0.42.7

- Decode optional route opener details while accepting older `supervisor.routes` replies.

## 0.42.6

- Decode optional `layer` and `path` on project settings file diagnostics.
  Require subc-config 0.1.5.

## 0.42.5

- Preserve optional settings file errors and incomplete observations in
  `config.status` replies.

## 0.42.4

- Add local operator control bodies for reading, setting and recovering the
  agent policy trust root. Require subc-protocol 0.37.6.

## 0.42.3

- Define the `config.settings.projects/v1` wire capability, opt-in project watches,
  project and workspace identifiers on watch and plan diagnostics, non-blocking
  capture skips, and optional root I/O health. User-only encodings are unchanged.
- Rust callers constructing a watch request or a plan refusal must supply the
  new optional fields. Require subc-protocol 0.37.5.

## 0.42.2

- Expose pending module declarations in configuration status and settings.

## 0.42.1

- Supersedes the unpublished 0.42.0 settings surface before its first release.
- Add optional per-module `file_error` diagnostics to settings rows, watch changes and show replies without changing approved status fields.

## 0.42.0

- Add typed settings reads: `config.modules`, `config.schema`, `config.show`
  and `config.watch`, including layer documents, leaf sources and replacement
  resync events. Status strings remain open to future values.
- Keep existing configuration request and response encodings unchanged.
- Add optional `base_generations` and `edits` to `config.plan`, optional field
  refusals to plan views, and digest-addressed `config.plan_get` and
  `config.plan_discard` requests and replies. Existing bodies are unchanged
  when the new optional members are absent.
- Workspace and project edits return `layer_not_served` until their layers are
  served. Daemon settings are not editable through this surface.
- Rust callers constructing `ConfigControlRequest::Plan` must supply
  `base_generations: None, edits: None` for file-based planning.

## 0.41.0

- Add standalone `scope.watch` request, snapshot and terminal push shapes, with open lifecycle state/event readers. Advertised as a new module control operation.
- Require subc-protocol 0.37.2, released alongside.

## 0.40.2

- Add optional `changed_pending` rescan rows and pending module-status values,
  with the activation boundary for each unapplied field. Older wire readers
  may ignore them; absent fields decode as empty lists.
- Rust struct literals for `SupervisorRescanResult` must initialize
  `changed_pending` (use an empty vector when there are no pending edits).

## 0.40.1

- Add optional script content and runtime details to supervisor status entries.

## 0.40.0

- **Rust migration:** `ConfigControlRequest::PlaceProgram` adds `manifest`;
  existing variant literals must add `manifest: None` to retain their behavior.
  The optional offline manifest records development origin evidence, not an
  approval. Supervisor `spawn_generation` and `spawn` fields count process
  launches; promoting a candidate registration does not renumber its launch.

## 0.39.0

- Adopt protocol 0.37 public types. **Rust migration:** `RouteCloseReason`
  includes `AuthorityChanged` and is now non-exhaustive; downstream matches
  must include a wildcard arm. This coordinated dependency upgrade requires
  updating applications that exchange protocol types with this crate.
- Add standalone configuration status, plan, approval, apply, stamp, unstamp,
  history and rollback requests and replies without extending legacy exhaustive
  control enums. Plans bind approval to immutable inputs; status separates
  approved, active, pending and refused generations and reports approval
  channels and restart requirements. A proposal is not an approval.
- Add registration provenance, bounded claim bodies, catalog watches and
  optional caller/target authority metadata. `nonce_verified` now means a
  verified spawn or prefix binding, including a private registration channel or
  claim, not necessarily presentation of a launch nonce. Do not use catalog
  discovery as authorization evidence.
- The configuration gate ships with the stamp off; unstamped installs behave as
  before. Stamped installs use the approved store and require child-channel
  support; script entry points are refused. Clients should display delivery
  outcomes and rollback plans, including programs requiring renewed review,
  rather than treating an approval response as completed delivery.

## 0.38.3

- Require protocol 0.36.3 for the additive live role-declaration update contract; client-facing catalog bodies are unchanged.

## 0.38.2

- Mirror optional operation_deferral metadata in non-exhaustive CatalogEntry, omitted when absent. Require protocol 0.36.2.

## 0.38.1

- Add optional `measured_at_ms` timestamps to tree, daemon and agents resource readings. Omitted timestamps remain compatible with older frames; readers ignore unknown additions. A retained tree can accompany an open-set `tree_unavailable` reason describing a failed newer observation.

## 0.38.0

- **Rust migration:** `TreeReading`, `ProcessGroup`, `TreeOwn`, `CpuLastHour`, `DaemonResources`, `AgentCommandResources`, `ChildResourceReading`, and `PendingReloadVerdict` are now non-exhaustive. Replace external struct literals with their required-field `new` constructors and `with_*` builders; optional metadata defaults to absent or empty. This keeps future optional resource fields source-compatible. `SupervisorEntry` already uses this construction API. JSON field names and decoding remain unchanged.
- Add optional `TreeReading.own: TreeOwn` for the module root's attributed CPU and memory, with the row's optional CPU lower bound. `tree.groups` now contains only child processes, retaining children whose program name matches the root. Root and emitted child-group shares cannot exceed their module row; older JSON readers ignore `own`.

## 0.37.0

- Adopt the coordinated protocol 0.36 scope-type dependency family. **Rust migration:** add a wildcard arm to any `ScopeKind` match; `ScopeKind` is now non-exhaustive and includes `Federated`. Existing wire traffic to non-declaring providers is unchanged.

## 0.36.0

- Add an optional `cpu_last_hour.bound` independently of the cumulative CPU bound, so a recent-hour uncertainty can expire without claiming lost lifetime CPU was recovered.

- Program groups report only live processes' CPU already credited to their module or agents total, with optional lower-bound metadata. The groups' CPU sum cannot exceed that enclosing total, which also retains exited processes' work.
- Add optional CPU lower-bound and unmeasured-finish metadata. Omitted program groups decode as none, while required resource numbers still reject omission rather than becoming zero.

- Add optional `SupervisorEntry.tree_unavailable`, an open snake_case reason string for a missing tree measurement. `not_yet_measured` distinguishes a reporting daemon from an older daemon without resource-tree support; measured tree fields remain unchanged.
- Report cumulative module-tree CPU/memory, program groups, daemon resources, agent-command totals and sampled last-hour CPU. Unknown readings remain optional. Replace the memory-only SupervisorEntry.subtree member with tree. Adopt the breaking protocol release.

## 0.35.1

- Add optional `CatalogEntry::display_name` and `with_display_name`. Absence preserves existing catalog JSON; non-exhaustive construction keeps the Rust API additive. Require protocol 0.34.5.

## 0.35.0

- Breaking: `ClientControlRequest::RouteOpen` gains `busy_refusals: Option<bool>` and `ClientControlResponse::RouteOpen` gains `request_window: Option<usize>` and `watch_window: Option<usize>`. The request member and both reply members are omitted on the wire when absent; older peers decode unchanged. Upgrade callers together.

## 0.34.1

- Add optional `CatalogEntry::provenance` and `with_provenance`, using the manifest's build provenance type. Absence is omitted and preserves existing catalog bytes; catalog decoding remains lenient and construction remains non-exhaustive.

## 0.34.0

- Breaking: use protocol 0.34 identities in route opens. Construct them with `BindIdentity::new(harness, session)`. For project attribution, register or select a session scope carrying `workdir` and optional `project_id`, then pass its `ScopeSelector` in `route.open.scope`; the daemon supplies the scope stamp. Upgrade the protocol and control crates together.

## 0.33.7

- Add an optional `subtree` memory reading beside the single-process resources in supervisor lists. The reading names its source and process count, or explains why it is unavailable. Existing reading types and absent-field bytes stay unchanged.
- Cgroup swap is optional: an absent `swap_bytes` means swap is not accounted, not that its usage is zero.

## 0.33.6

- Add `daemon.shutdown_intent` request and reply variants. Only `intent: "restart"`
  is accepted; the reply reports `expires_at_ms` for the 120-second announcement.

## 0.33.5

- Add standalone, non-exhaustive `ConnectionDescribeRequest` and `ConnectionDescribeReply` bodies for `connection.describe`, without changing the exhaustive control enums. The reply describes the caller's local transport and currently recognised operator app.
- Document the typed Rust client's `app.open` call and daemon-produced `app-open-v1` samples alongside the control operations.

## 0.33.4

- Add `CatalogEntry::confirm_operations` and `with_confirm_operations`, mirroring the manifest's list of management operations guarded with `operator.confirm`. Absent means unknown; absence is omitted and keeps existing catalog bytes. The daemon relays it and refuses nothing on its basis.
- Add standalone `app.open` bodies, kept out of the exhaustive control enums so no existing match changes: `AppOpenRequest` (`{"op":"app.open","app":"<id>"}`), `AppOpenReply` with `launched` and `already_running` constructors, the open string enum `AppOpenStatus`, `ops::APP_OPEN`, and the refusal codes `app_open_not_used`, `app_open_disabled`, `app_unknown`, `app_not_installed` and `app_verification_failed` (`APP_OPEN_ERROR_CODES`, in the order the daemon checks them).
- Requires `subc-protocol` 0.33.5. `route.open` may carry `identity.build_class` through the protocol's `BindIdentity`; omitted when absent, so existing request bytes are unchanged.

## 0.33.3

- Add `CatalogEntry::flow_operations` and `with_flow_operations`, mirroring the manifest's list of management operations served to flow-scoped calls. Absent means the module did not say, not that it admits none; absence is omitted and keeps existing catalog bytes. `CatalogEntry` remains non-exhaustive and builder-compatible.

## 0.33.2

- Add optional `SupervisorEntry::next_retry_at_ms` and its builder method so operators can see when a failed module will retry after exhausting its restart budget. This Unix-millisecond estimate is recomputed from the daemon's monotonic countdown on each read; macOS sleep pauses the countdown. `SupervisorEntry` remains non-exhaustive, and absent retry times are omitted so existing response bytes are unchanged.

## 0.33.1

- Add `CatalogEntry::role_declarations` and `with_role_declarations`, mirroring opaque per-role objects from the registered manifest. Empty maps are omitted, preserving legacy catalog bytes. `CatalogEntry` remains non-exhaustive and builder-compatible.

## 0.33.0

- Minor bump because this crate's public types come from subc-protocol, which moves to 0.33.0 (`ToolCallRequest` gains the optional `output_refs` member). A consumer that also depends on subc-protocol directly must move both together, or two incompatible copies of the protocol types would meet. No other change.

## 0.32.7

- Add `CatalogEntry::operation_payload` and `with_operation_payload`, mirroring the manifest's operation-name-to-limit map so federation gateways can discover accepted request payloads. Empty maps are omitted and preserve existing catalog bytes. Requires subc-protocol 0.32.12.

## 0.32.6

- Add optional `configured_enabled` and `with_configured_enabled` to non-exhaustive `SupervisorEntry`. Absent values are skipped and older list entries retain their bytes. The value comes from the daemon's loaded configuration; compare it with runtime `enabled` rather than treating it as a drift flag. This is additive: lifecycle acknowledgement types and bytes are unchanged, including `ClientControlResponse::SupervisorAck` literals and field patterns used by published clients and daemons.

## 0.32.5

- Add optional `ActivityActor.workdir` and `project_id` from the route scope. Absent values preserve existing activity bytes. Code that builds `ActivityActor` with a struct literal must add the two fields.

## 0.32.4

- Add optional `CatalogEntry.rich_ui` and `nonce_verified`. Both are omitted when absent/false, preserving legacy catalog bytes. The daemon copies rich-UI metadata from the registered manifest and sets `nonce_verified` only when HELLO passes the launch-nonce check required for a reserved module or swap candidate.

## 0.32.3

- Add `ClientControlRequest::SupervisorRescanChecked { preview, candidate, expect }` (op `supervisor.rescan_checked`). `preview: true` with `candidate` parses and previews caller-supplied configuration text without writing or applying it (at most `RESCAN_CANDIDATE_MAX_BYTES`, 1 MiB) and applies nothing; `preview: false` with `expect` applies the daemon's config file as `supervisor.rescan` does, after refusing `config_changed_since_preview` when the file's SHA-256 or the staged generation (daemon incarnation and counter) no longer matches. Any other combination is refused `invalid_control_body`. Send it only to a daemon advertising `rescan-candidate-preview/v1` (`RESCAN_CANDIDATE_PREVIEW_CAPABILITY`). `SupervisorRescan { preview }` is unchanged.
- `SupervisorRescanResult` gains `module_actions` (per module `restart`, `reload`, `start` or `stop`, with the changed parts, drain budget and busy-gauge readings), `earlier_pending` and `expect`, filled only by a candidate preview. Empty and absent values are skipped, so `supervisor.rescan` replies keep their bytes. New types: `RescanExpect`, `StagedGeneration`, `RescanModuleAction`, `RescanModuleActionKind` (an open string enum), `BusyGaugeReading`.
- `ClientControlResponse::ServerDescribe` gains optional `config_path`: the config file the daemon reads, never canonicalized, sent only when absolute. Older readers ignore it.
- Code that builds `SupervisorRescanResult` or `ServerDescribe` with a struct literal, or matches `ClientControlRequest` exhaustively, must add the new fields or arm.

## 0.32.2

- Add standalone non-exhaustive `scope.served_by` request and reply bodies with an open answer enum, preserving exhaustive enum source compatibility.

## 0.32.1

- Add `CatalogEntry.operation_delivery` and `with_operation_delivery` to mirror management delivery hints from the registered manifest. Values use subc-protocol 0.32.5's open `OperationDelivery` type: unknown strings survive, and only `"watch"` on a declared query is subscribable. Empty maps are omitted so existing catalog replies retain their wire bytes. Older readers ignore the additive field.

## 0.32.0

- `PendingReloadVerdict` gains `spec: Option<LaunchSpecAgreement>`: whether the running process was started with the module's currently configured launch inputs (program, arguments, configured environment and protocol). `Match`, `Mismatch`, `Unavailable { reason }` (`not_running`, `spawned_spec_unavailable`), or `Unknown` for a status a newer daemon sends. `None` means the daemon predates the field, never agreement. Breaking for code that builds `PendingReloadVerdict` with a struct literal: add `spec`.

## 0.31.0

- **Breaking dependency upgrade.** Use subc-protocol 0.32 scope selectors with optional bind proofs. Existing selectors serialize unchanged when the proof is absent.

## 0.30.0

- **Breaking.** Requires `subc-protocol` 0.31. Public control types carry protocol types, so consumers must upgrade control and protocol together to avoid incompatible copies. Replace `ScopeStamp` literals with `ScopeStamp::new` and its `with_*` setters, and account for optional `call_mode` in raw `ModuleControlRequest::RouteBind` constructors and exhaustive patterns.
- Call-mode providers declare `call-modes/v1` only after reading every bind's mode, handling classic, codemode and flow, and refusing `CallMode::Unknown`. Legacy non-delegating run and flow binds remain supported; delegating runs require the new capability. Control operations otherwise keep their existing behavior.

## 0.29.5

- Add the `running_executable_permission_denied` running-image unavailable reason for Linux non-dumpable processes. Keep the existing unavailable wire envelope so older readers retain the new reason as an unknown string. Exhaustive Rust matches on `RunningImageUnavailableReason` must account for the new arm.
- Add the `process_hidden` unavailable reason and optional `SupervisorEntry.waiting_for_previous_pid` for a module blocked by a previous hidden instance. The previous PID is separate from the daemon's currently supervised process identity; old payloads and readers remain compatible.

## 0.29.4

- Add standalone, op-tagged activity record, query and subscribe request/response types, ledger entries, actor citations and cursors. The exhaustive `ClientControlRequest`, `ClientControlResponse` and `ClientControlPush` enums are unchanged; dispatch activity bodies using the operation name in each body's `op` field.
- Add activity operation names, refusal-code constants and the `activity-ledger/v1` capability. Query replies require a current-incarnation `head` cursor; record requests contain no caller-supplied actor.

## 0.29.3

- Add optional `launch_nonce_source` to supervisor list entries and daemon-observed module provenance for per-spawn Windows pipe consumption. Older payloads still decode, and the fields are omitted when no observation is available.

## 0.29.2

- Add `RunningImageEvidence::WindowsSpawnFileId` (volume serial number and full 128-bit file ID) and the `windows_working_set` memory kind, so Windows reports a running-image check and resource readings instead of "unavailable". Older readers decode the new evidence as unknown. `RunningImageEvidence` is not `#[non_exhaustive]`, so a downstream crate that matches it exhaustively must add the new arm.

## 0.29.1

- Add optional manifest-mirrored bus event declarations to `CatalogEntry`, omitting the field when the manifest has no event declaration.

## 0.29.0

- **Breaking.** `CatalogEntry` and `SupervisorEntry` are `#[non_exhaustive]`; build them with `new` and the `with_*` setters, so later fields are not breaking. Requires `subc-protocol` 0.30. Wire bytes are unchanged.

## 0.28.0

- Takes subc-protocol 0.29.0: `ToolCallRequest.preset` and `ScopeAttributes.flow_id` are optional wire fields, but this release is breaking for Rust struct literals. Update protocol and control dependencies together to avoid incompatible public protocol types.

## 0.27.1

- Correct the restart drain override documentation: older daemons ignore the unknown field and use their normal drain budget, rather than refusing the request. No wire or runtime change.

## 0.27.0 — 2026-10-02

- Breaking Rust API: `RouteClosing` and `RouteClosed` gain `channels: Vec<u16>`, naming the receiving connection's affected routes. Struct literals and exhaustive patterns must include the field. Older wire pushes decode with an empty list; current serialization always emits the `channels` field.

## 0.26.0 — 2026-10-01

- Minor bump because this crate's public types come from `subc-protocol`, which moves to 0.28.0 (its `ToolCallRequest` gains an `origin` field; see that crate's changelog). A consumer that also depends on `subc-protocol` directly must move both together, or two incompatible copies of the protocol types would meet.
- Breaking: `ClientControlRequest::RouteOpen` gains `role_versions: Option<BTreeMap<String, String>>`, the provider-role versions the consumer speaks on the route (`{"tool-provider": "v1"}`). It is omitted on the wire when `None`, and an empty map means the same as `None`. Send it only to a daemon advertising `route-role-versions/v1`. New golden vectors: route.open with and without it.
