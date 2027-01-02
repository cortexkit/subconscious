# Changelog

## 0.52.58

- Add `SubcConsumer::app_open_with_show` and `SubcConsumer::app_show_watch` for Catalog page delivery without changing existing `app_open` calls.

## 0.52.57

- `terminal_confirm::while_program_asks` lets "Verify it's you" ask in this terminal about a program that the command starts, when that program asks polkit itself. Only on Linux; elsewhere it just runs the program.
- Connected Devices can tell the service which device added this computer with a code (`approver_place`, `supports_approver_place`), ask the person for that beforehand (`OperatorQuestion::place_adder`, `supports_approver_list_place_adder`), and name the computer that vouches for an app (`approver_offer_added_by`).

## 0.52.56

- `SubcConsumer::app_open_after_exit` lets the running app ask the service to open it again after it exits.

## 0.52.55

- Add `supports_update_consent` and `updates_withdraw_at`. Update approval operations require the connected service to advertise `update-consent/v1`.

## 0.52.54

- Connected Devices can send, start and withdraw signed update approvals over its module connection.

## 0.52.53

- `computer_read()` reads a portable snapshot of this computer's parts, versions, health, resources and update status. `computer_watch()` follows complete snapshots, starting with the current one. Both are available for the owner's app connection and Connected Devices' module connection.
- Connected Devices can ask for one waiting update's release notes with `ModuleHandle::computer_notes(part)`.

## 0.52.52

- An unanswered request that crosses a route's `GOODBYE` can still receive the daemon's proof that it was not sent. Managed calls can reopen the route and resend once instead of reporting an unknown outcome.

## 0.52.51

- On Windows Server, a program that runs in a remote session finds the service, although such a session has a temporary folder of its own.

## 0.52.50

- `supervisor_health_probe_reply` asks a module for its health now and returns the causes in its answer, too.

## 0.52.49

- `OperatorQuestion::start_approver_list_anew`: one yes gives this computer a new identity in Connected Devices and starts its list of approval keys anew. `ModuleHandle::supports_approver_list_start_anew` says whether the service can do that; another one isn't sent the member.
- `SubcConsumer::approver_start_anew` starts the list anew from a program of the owner, after a question in its terminal.
- Built with `subc-control` 0.52.41.

## 0.52.48

- `restore_active_reply` returns the whole answer to `restore.active`, for Backup and Restore.
- Built with `subc-control` 0.52.40.

## 0.52.47

- `SubcConsumer` can list approving devices and ask to allow or remove one on a local owner connection.
- `SubcConsumer::supervisor_drain_now` ends the time that a restarting module has for its accepted work.

## 0.52.46

- A request on a held route that the service refuses while the module drains (`module_reloading`) ends as `NotSent` with `DaemonRefusedBeforeForward`, as in `call`, so the caller can send it again. `CallError::code` returns the code for that cause.
- `ModuleHandle::approver_read` reads the service's approval list. `ModuleHandler::approver_changed` receives change notices without blocking the connection.
- Expose a direct opener's confinement status on `RouteBindRequest.peer` for providers declaring `peer-confined/v1`.
- `ModuleHandle::drain_waiting` reports the kinds of work a module is finishing and does nothing on older services.

## 0.52.45

- `ModuleHandler::presence_result` receives the service's verdict on a presence answer without blocking the connection.

## 0.52.44

- On Windows a connection to the service waits a moment while its pipe is busy. Two programs that connected at the same instant could be told that the service isn't there.
- Rust callers can read progress for one request and cancel it if the provider stops sending updates, without changing the call's deadline.

## 0.52.43

- Scope owners can check for `scope-billed-to-parent/v1` before asking the service to bill a scope to its parent.

## 0.52.42

- **For Connected Devices:** `ModuleHandle::approver_take_over`, `approver_offer`, `approver_end` and `approver_announced` tell the service which keys may approve on this computer, and `supports_approver_keys` says whether it keeps that list. `OperatorQuestion::approver_pairing` and `approver_key` go with the question of a pairing or an enrollment. `ModuleHandler::presence_review_request_with_proof` can add what the device signed; the answers to `presence.request` and to a settings card have the member `proof`.

## 0.52.41

- Cards that wait until a person answers (`consent/v1` with `waits: true`) have 24 slots of their own in a module. A few open ones no longer keep "Verify it's you" and other questions of the service from being handled.
- `ModuleHandle::restore_backup_seen` (Backup and Restore) and `restore_computers_seen` (Connected Devices) tell the service which backup was read and which computers the account has. The service names them in its question about a restore and takes no name or date from the plan.
- Update the typed requests and replies for the unreleased restore protocol, including the worker secret, journal acknowledgements and update-blocking status. `SubcConsumer::restore_drive_run` replaces `restore_drive`, which doesn't say when the record of a restore is lost.
- `restore_active` of a module and of a consumer returns an error when it can't read the answer. It returned `None`, which means that no restore runs. Every other restore call checks as well that the answer names the operation that was asked.
- Add `SubcConsumer::restore_source` to ask the local service about an exact backup before making a restore plan.

## 0.52.40

- `ModuleHandle::ask_operator` with `OperatorQuestion`, and `confirm_operator_review_in_words`, ask the person's yes with a phrase beside the English sentence, so that the system's window and a paired device can ask in the person's language. A service that doesn't read phrases gets the sentence alone.
- `SubcConsumer::find_provider` answers `NotOffered` although a module that never said what it offers has failed or was stopped. It answered `Unknown` as long as that module stood still. Only one that starts or restarts can still turn out to offer it.
- Add typed calls to read and act on the computer hold. `ModuleHandle::system()` and `counts_since_ms()` read the optional computer facts beside `machine_id`.
- `ModuleHandle::restore_own_todo` lets a module tick off what it asked the person to do, by the code that it gave.
- `ModuleHandle::restore_run`, `restore_active`, `restore_formats`, `restore_prepared` and `restore_backup_ready` are what the modules themselves need during a restore, the last three for Backup and Restore.
- `SubcConsumer::restore_begin`, `restore_undo`, `restore_stop`, `restore_drive`, `restore_next`, `restore_progress`, `restore_done`, `restore_formats` and `restore_todo_add` are the typed calls of `ck restore`.
- `trust_keys_get` on `ModuleHandle` and `SubcConsumer` no longer needs the feature `key-list`, which has no effect any more. Core 0.25.55 is the first released service that answers it.

## 0.52.39

- A paired-device relay can read optional confirmation words beside the English summary. Invalid words are ignored.

## 0.52.38

- `SubcConsumer::find_provider` answers `CapabilityProvider::OlderService` when an older service can't list modules that
  don't run. It answered `Unknown` there, as for a service that will know in a moment, so a caller couldn't tell whether
  waiting helps.

## 0.52.37

- `SubcConsumer::restore_status`, `restore_watch`, `restore_todo`, `restore_resume` and `restore_dismiss` let an app on the same computer show a restore and act on it. A service that has them lists `restore-run/v1` in `server.describe`.
- `ModuleHandle::restore_status`, `restore_watch` and `restore_todo` let the registered Connected Devices module show the restore of a lost computer on paired devices and tick off what is left to do. A service before core 0.25.55 answers `unknown_control_op`.
- `SubcConsumer::app_open` waits up to 295 seconds, whatever `call_timeout` says. The service answers after it has put a waiting version in place, or after a person has answered about a test build, and an app showed an error meanwhile.

## 0.52.36

- `SubcConsumer::restore_run` and `SubcConsumer::restore_active` ask the service about the restore of a lost computer, for a module or for its program while the module is stopped. A service before core 0.25.55 answers `unknown_control_op`.

## 0.52.35

- `SubcConsumer::config_plan_level_all` prepares plans to save a safety preset, including values that already match their defaults.
- Modules can implement `ModuleHandler::health_answer` to attach causes. Existing `health` handlers send the same replies as before.

## 0.52.34

- A module waits up to 20 seconds for the service's answer when it connects at its start, no longer 2. On a slow computer that starts all modules at once, a module gave up and counted as crashed, and after a few times it stayed off.
- Linux: modules that take their registration channel themselves instead of using `serve` show their own name in `ps` and `top`, too. `subc-os` does it now.

## 0.52.33

- `find_provider` reports ambiguity if two providers start between its catalog requests, rather than saying the service can't tell who offers the capability.
- When CortexKit restarts, a call or a subscription that hasn't been sent waits up to a minute for the service to return, also if it already had its route when the connection was lost. Before, a request that already had its route gave up after about 3 seconds, and one that still had to open a route went on for up to 90. The call's own `timeout` can still end the wait sooner. It is 30 seconds by default, so set a longer one if you want the full minute. A `reconnect_backoff` that you choose keeps its own limit, and calls that may have been received are still not repeated.
- When CortexKit doesn't answer in that time, the error says so in plain words, that the call wasn't sent, and what to do: try again once later, or have the computer checked with `ck doctor`.
- Use `RESTART_SELF_OS_PERMISSION_GRANTED` to ask for a new process after a person grants an OS permission.
- A module whose request for its settings gets no answer in time asks again, after 5 seconds at first and after a minute at most, until the service answers. Before, a module that started while the computer was busy could wait for its first settings until somebody changed one. Modules that call `refresh_config` for this themselves can keep it; it does no harm.
- Setting the computer's clock back no longer ends a healthy connection at the moment a call runs into its time limit.
- Many small messages cost less processor time: a connection reads those that arrive together at once, not each in two or three parts.
- A call or subscription with a body over 64 MiB fails at once and names the size. Before, it opened new routes in a loop until its time was up.
- A module's question is answered by the handlers of the call it belongs to. Before, calls with different `ReverseRequestRegistry` values shared a route when their handlers had the same names, and the first call's handlers answered for all. Give one registry, or clones of it, to the calls that should share a route, and close the route when you are done with it: a new registry for each call opens a new route each time.
- `operator_app_candidates` and the connections of the desktop app find a service that was installed with another data folder. They read it from the definition of the service, still not from the environment.
- `SubcConsumer::find_provider` tells an installed provider that restarts, was stopped or failed (`Away`) from one that nobody has here (`NotOffered`), and says `Unknown` while the service can't tell. `resolve_provider` answers `CapabilityUnprovided` to all three, so a caller that goes on without the provider did that also during an update.
- `resolve_provider` and `resolve_providers` ask the service only for the modules with that capability, not for the whole list of modules. Older services still send it.
- Add `ModuleHandle::config_edit_note` for Agent Foundational Toolkit: it tells the service which agent changed a settings file. A service that doesn't list `config.edit_note` gives `ScopeCallError::NotSupported`, and nothing is sent.
- Export `ConfigPlanAuthor`, `ConfigAuthorRow` and `ConfigAuthorBy`, the types of the new members of `ConfigPlanView` that say who changed a plan's settings files.
- When a module takes a question back, it can go away instead of staying on the screen. Register the handler with the new `on_request_cancellable`, whose token is cancelled when the module takes its question back or the route ends. For handlers registered as before, only the late answer is dropped.
- An answer to a module's question is never sent over a new connection when the one that the question came on is lost. Before, in rare cases another module could get it as the answer to its own question.
- A question that a module takes back at the moment its answer is ready always ends as cancelled. Before, the answer could still be sent.
- A module with large requests needs less memory: a request's body is kept a second time only if it is binary.
- The documentation of `close_route` says when it closes more than one route: with a `ReverseRequestRegistry` that no call has carried.

## 0.52.32

- A connection that a module opens before it has registered is refused ("the module's own connection isn't open") where it has no launch nonce, as with Settings protection on. Open it again after registering. Before, the connection stayed open without a proof, and the service treated all its routes as those of any local program: after a restart of the computer, the message bus could not read its hub until it was restarted.

## 0.52.31

- Add `registration::prove_connection`: a module with a client connection of its own, instead of a `SubcConsumer`, proves to the service that the connection is its own. With Settings protection on there is no launch nonce for `route.open`, so without this proof its routes would count as those of any local program.
- A failed claim says why, for example "claim authentication failed: claim_invalid". Before, all reasons looked the same in a module's log.

## 0.52.30

- Export `ConfigWaitingModule`, the row in the new member `waiting_modules` of `ConfigPlanView`: a module that isn't running, whose changed settings wait. `ConfigPlanView` also has `nothing_to_approve` for a plan in which nothing else changed. Offer no approval for it.

## 0.52.29

- A dead connection is also noticed when opening a route gets no answer in time, also while the next call is already waiting or a subscription such as `catalog_watch` is running. The next call then runs on a new connection. Before, every call waited out its whole time. A module that is only slow doesn't cost the connection.
- A call or subscription whose route was still being opened when the connection was lost opens it again on the new connection, within its own time. Before, it ended with `NotSent`, although nothing had reached the module.
- Add `SubcConsumer::trust_keys_get` behind the `key-list` feature: a program that isn't a module gets the signed list of CortexKit signing keys with the same `TrustKeysReply` and `TrustKeysError` as `ModuleHandle::trust_keys_get`. `TrustKeysError::Unsupported` means that the service doesn't know the operation.
- Add `SubcConsumer::config_fleet_renew`: when a person's device gets a new approval key, an app gets the shared settings that the old key signed as unsigned records, shows them to the person and signs them with the new key. It needs `subc-daemon` 0.73.3; an older service answers `unknown_control_op`.

## 0.52.28

- Add `SubcConsumer::config_apply_outcome`, which says whether a change was applied or waits for the person's approval (`ConfigApplyOutcome`). The service lets a change wait when a process of a module applies it while settings protection is on. `config_apply` returns the error code `WAITING_FOR_APPROVAL` (`waiting_for_approval`) then.
- A module that declares settings without implementing `config_review` refuses nothing any more. The default refused every settings change, so on an installation with such a module settings protection couldn't be turned on. The service checks the settings against the module's schema in any case.

## 0.52.27

- `PermissionSetupResolveReply` (from `subc-control` 0.52.20) has `app_path()`: the folder of the macOS app around the program that a person drags into System Settings, or `None` for a plain program file.

## 0.52.26

- `confirm_operator` and the other confirmations wait 295 seconds instead of 290, so that the service's answer that nobody answered arrives before they give up. They returned `ConnectionLost`.

## 0.52.25

- Add `ModuleHandle::restart_self(reason)`: a module whose settings declaration changed while it runs, for example because a person installed an add-on package, asks the daemon for a planned restart. `true` means that it is scheduled, `false` that the daemon is too old. Don't use it to get rid of a fault: exit instead, so that the daemon counts it.
- Add `CallError::refused_by_service`: whether the CortexKit service itself refused to open a route, or passed on the module's answer.
- Export `HookEntry`, `ModuleHooks` and `ModuleHooksError`. A module declares with them what it does in chats (`ModuleManifest::builder(..).hooks(..)`), and a reader gets it in `CatalogEntry.hooks`.

## 0.52.24

- Add `SubcConsumer::config_stamp` and `config_unstamp`, which prepare the plans that turn settings approval on and off. `programs` in the view of the first names every program file that it approves.
- Add `SubcConsumer::config_plan_program`: a plan that approves the changed program files of one module and nothing else. They are in `program_changes` of its view.
- Add `SubcConsumer::config_program_check`: whether modules could start with program files that aren't installed yet. With no modules in the request it only tells whether settings approval is on.
- `ConfigStatus` has `approval`: whether settings approval is on, since when, and how a person confirmed that.
- Export `ConfigDifference` and `ConfigModuleSet`, the rows and names in the new members `not_standard` and `module_set` of `ConfigPlanView`.

## 0.52.23

- Add `SubcConsumer::config_show_with_notes`: `config_show` with a list of `ConfigSettingNote`, which say what the module's last update means for its settings. The list is empty without settings approval.

## 0.52.22

- No change in the library: its dependencies are newer.

## 0.52.21

- Add `OperatorConfirmError::PresenceAccountWithoutPassword` for `operator_presence_unavailable` with `detail.reason` `account_without_password`: the account has no password, so nobody can confirm. Its text says how to set one. Before, such a refusal looked like `Declined`.
- Add `SubcConsumer::app_trust`, with which a development build of an app on macOS can ask the person to trust exactly that build. First call the new `app_trust_connection`: the `AppTrustConnection` it returns has the code hash to show, and `offers_app_trust()` says whether the service can compare it. `app_trust` uses only that connection, sends at most once, and withdraws the question when its future is dropped. It returns the trusted entry or an `AppTrustError`.
- `ModuleHandle::confirm_at_this_computer` asks for a yes that only a person at this computer can give: no paired phone or desktop is asked, and no shortcut applies. It returns `OperatorConfirmation` with `answered_at` and `interactive`. Before you sign anything with such a yes, check `is_from_person_at_this_computer()`. A service that doesn't advertise `operator-confirm-answer-at/v1` gets no request, and the call returns `OperatorConfirmError::Unsupported`.

## 0.52.20

- Linux: new `terminal_confirm`. A command calls `terminal_confirm::enable()` before a request that "Verify it's you" may guard. On a computer without a screen, or over SSH, the question for the account's password then appears in that command's own terminal. It does nothing on other systems and without a terminal. Its documentation says what a command has to respect.
- `ServerDescription::operator_prompt` says whether "Verify it's you" can be asked on the daemon's computer, before a command shows a code or starts something that needs it.
- Linux: a module that the CortexKit service started shows its own name in `ps` and `top` again, not a number.

## 0.52.19

- `SubcConsumer::app_open` documents the new refusal `app_updating`.

## 0.52.18

- Add `SubcConsumer::catalog_snapshot(module_id)`, which returns the module list together with `catalog_complete`. With it you can tell a module that isn't set up on this computer (`Some(true)`) from one that the service hasn't listed yet (`Some(false)`: ask again after the next `catalog_watch` event). `None` comes from an older service and means unknown. `catalog_list()` and `CatalogList` are unchanged.

## 0.52.17

- Dropping the first request while a route is opening no longer fails other requests waiting for that route. Each request still has its own retry limit.
- Connection facts distinguish an unfinished identity check from a connection the daemon checked but did not recognise.

## 0.52.16

- Change `confirm_operator_review` daemon-refusal mapping: codes shared with `confirm_operator` now return `OperatorReviewError::NotConfirmed` with the same `OperatorConfirmError`, including a person's decline, a recent-decline back-off and a timeout. `operator_presence_unavailable` with reason `review_unsupported` returns the new `NoReviewSurface`. Review-document refusals and unknown codes remain `Refused { code, path }`. No module on any master branch calls this API yet, so this mapping correction intentionally ships as a patch release.

## 0.52.15

- Add `ModuleHandle::trust_keys_get(refresh)` behind the new `key-list` feature, which is off by default. It returns the daemon's stored signed list of CortexKit signing keys, or asks the daemon to refresh it first. `TrustKeysError` keeps the daemon's error code. A daemon that doesn't advertise `trust.keys_get` gets no request, and the call returns `Unsupported`.

## 0.52.14

- Allow decoded settings views to retain unknown source names through `ConfigView::source_layers()`. The SDK still refuses to apply a view with an unrecognized source or pass it to a review hook.
- Add `SubcConsumer::reconnect()`, which closes the current connection and opens a new one under the same consumer, for example so that a desktop app trusted after it connected gets its `operator_app` mark without replacing the consumer its feeds share. Observers see an ordinary `Dropped`, then `Restored` with a new epoch. Calls made together share one reconnect. Failures are the new `ReconnectError` (`GaveUp` or `Closed`).
- After `Restored`, whatever its cause, feeds do what they already did after a lost connection: subscribe again, get new route handles, and check a call that ended as `OutcomeUnknown` before repeating it.
- Add typed permission setup requests and a Desktop snapshot watch. The SDK sends them only on the connection that advertised the operation, never replays them across reconnects, and exposes daemon refusal codes without message or detail fields.
- Re-export the `permission.status` management bodies for peers. They refuse unknown and repeated fields. No handler or consumer helper is added.
- Fix target-pinned opens failing with `RouteTargetPinUnsupported` for the rest of a connection after one slow `server.describe` reply. Only a daemon that answers without the capability gets that cause now. While the daemon has not answered, a pinned open asks again and otherwise fails as `NotSent` with `NotSentCause::BeforeQueue`, which is safe to repeat; opens without a pin go on as before and ask again after 30 seconds.

## 0.52.13

- Expose the daemon-reported `ConnectionFacts::dev_build()` as advisory diagnostics. Its presence does not grant trust, and older replies can omit it.
- Add `SubcConsumer::app_launch_check()` to read the daemon's advisory launch readiness on an owner-local connection, without launching or prompting. Readiness does not identify or authorize the current connection.

## 0.52.12

- Add operator review confirmation and readiness on module connections, a verified Desktop review watch and answer helper, and a separate cancellable review handler for paired-device presence. Review confirmation never falls back to a summary-only request.

## 0.52.11

- `OperatorConfirmError`'s `Display` text calls the computer's approval check "Verify it's you". A check that ran but failed or went unanswered reads "Not done. Verifying it's you didn't complete." (with "in time" for `PresenceTimedOut`). Variants and wire codes are unchanged.

## 0.52.10

- Claim failures name what they used: a claim that fails after connecting carries the real endpoint and connection file in its existing `Connect` fields instead of `claim binding` and an empty path, and a claim that fails before dialing says so.

## 0.52.9

- User-facing text says Fonso for the partner (Alfonso stays the app name).

## 0.52.8

- Expose the daemon's settings layer parser in `config`. The module example now reads settings with the same rules during review and when falling back to a local file on an older daemon.

## 0.52.7

- Add a handler for presence requests on any paired device, with the same cancellation signal as the original device-route handler.

## 0.52.6

- Add `SubcConsumer::supervisor_health_reports`, which reads `supervisor.health` with the daemon's own observation of each module (`observed`: unhealthy when calls fail, go unanswered, or the module stays not ready). `supervisor_health` is unchanged.

## 0.52.5

- Add typed `SubcConsumer::updates_status` and `SubcConsumer::updates_watch` reads for the daemon's update check status, including refresh outcomes and the watch lag error code.

## 0.52.4

- Add `ModuleHandle::config_fleet_deliver` so the module that keeps the fleet's device keys can deliver signed settings records over its existing daemon connection.

## 0.52.3

- Add Windows `app_launch` helpers for modules that drive their own registration connection. Build launch and settle requests and manage the two duplicated Windows handles with a single explicit ownership transfer from a trusted daemon reply.

## 0.52.2

- Require subc-protocol 0.40.4 and subc-os 0.1.69.

## 0.52.1

- Add `SubcConsumer::app_confirm_screen_reader` and `AppConfirmScreenReaderOutcome` so Alfonso Desktop can read how long it may reuse a local check. Existing `app_confirm` outcomes are unchanged.

## 0.52.0

- Use `subc-control` 0.52 so settings readers can pass `ConfigThrough::Fleet` to preview defaults plus fleet settings. This re-exported enum is now non-exhaustive.
- `config_fleet_status` exposes the optional fleet-records digest on held and pending records.

## 0.51.2

- Use `subc-control` 0.51.2 so the typed catalog exposed by `CatalogEntry` retains optional `configured_enabled`. A row without the member decodes it as `None`.

## 0.51.1

- Add `config_plan_fleet`, which plans a fleet-wide value for a setting marked
  `x-ck-fleet` and returns the unsigned record to sign, and
  `config_fleet_status`, which reports what this computer did with each held
  fleet setting record.

## 0.51.0

- **Breaking for Rust crate users:** use `subc-control` 0.51 so the SDK's re-exported Settings watch types include the new `problems` field on `ConfigWatchEvent::Change`. Use the same `subc-control` release line when passing control types between crates.

## 0.50.5

- Expose the declaration receipt's saved settings diagnostics on `ModuleHandle`.

## 0.50.4

- Support `AppConfirmAction::ApproveGrant` through `SubcConsumer::app_confirm` and re-export the target enum.

## 0.50.3

- Tests only: verify managed routing returns a missing-role refusal after one
  `route.open` and preserves the daemon's detail.

## 0.50.2

- `operator.confirm` errors name the paired-device reasons. When the check runs on a
  paired phone or desktop, `detail.reason` `no_key` decodes as
  `OperatorConfirmError::PresenceNoKey`, `not_connected` as `PresenceNotConnected`,
  `withdrawn` as `PresenceWithdrawn`, and `timed_out` as `PresenceTimedOut`. Before, all
  four decoded as the bare `PresenceUnavailable`. Every variant still refuses the write.

## 0.50.1

- `ConfigSafetyQuestionResponse` keeps the `default` level and the `never_changes` lines
  the daemon sends; both are `None` from a daemon that sends neither.

## 0.50.0

- Support `AppConfirmAction::ApproveForComputer` through `SubcConsumer::app_confirm`. The re-exported action enum has a new variant.

## 0.49.3

- Add `SubcConsumer::app_confirm` with typed outcomes, a 290-second deadline, and prompt withdrawal if the future is dropped.

## 0.49.2

- Add `SubcConsumer::config_safety_question` to read the safety question's
  answer state and card copy, and `config_safety_asked` to record an answer.

## 0.49.1

- Add `OperatorConfirmError::PresenceAppOnly` for `operator_presence_unavailable` with
  reason `app_only`: the safety level allows the action only from the Alfonso app.

## 0.49.0

- Read and plan daemon safety levels and authorize module control on the current
  connection. Use the new configuration, control, protocol, and transport
  release lines.

## 0.48.7

- Add typed `SubcConsumer` methods to read and plan safety presets and request
  approval for module control on the current connection.

## 0.48.6

- Add `ModuleHandler::presence_request` for daemon phone presence requests.
  The handler receives a cancellation token; modules that do not override the
  hook answer `unavailable` with reason `not_supported`.

## 0.48.5

- Expose `CatalogState` and `CatalogEntry.is_running()` for catalog readers.
- `resolve_provider` and `resolve_providers` only consider running catalog
  entries when resolving a capability.

## 0.48.4

- Add `RequestPools::with_long_held_wait_limit` so modules can bound how many
  requests wait for a long-held slot and supply the error reply for excess
  requests. The default pool and unconfigured long-held pools are unchanged.

## 0.48.3

- Add target-pinned cancellable calls that preserve reply flags, for both
  ordinary and framed requests. Add explicit target-pinned route opens for
  scoped and unscoped routes, sharing the pinned managed route cache.

## 0.48.2

- Return `OperatorConfirmError::PresenceSetupRequired` when the computer's
  check needs setup, and `PresenceBusy` when it is busy.
- Client-side confirmation failures that used to be `PresenceUnavailable`
  are now `ConnectionLost`.

## 0.48.1

- Add typed `SubcConsumer` methods to list supervised processes, read retained
  supervisor logs, and subscribe to live supervisor logs.

## 0.48.0

- Expose settings dependency facts returned by `config_schema` and `config_show`.
- Breaking: `ConfigSchemaResponse` and `ConfigShowResponse` gain a public
  `dependencies` field, so struct literals must name it. Requires subc-control 0.48.

## 0.47.5

- Add `call_with_target_pin` and `close_route_with_target_pin` for managed
  routes pinned to a catalog entry's incarnation and spawn. A pinned call
  fails as not sent rather than opening against a different spawn or a daemon
  that does not advertise target pinning.

## 0.47.4

- Add `ServeOptions::with_drain_daemon_shutdown` and a `DaemonShutdown` drain
  reason so supervised modules can distinguish loss of their kept processes
  from a module restart.
- Add `OperatorConfirmError::PresenceTimedOut`, returned when the daemon
  answers `operator_presence_unavailable` with `detail.reason` `timeout`: the
  prompt was shown and nobody answered it in time. Before, this was
  `PresenceUnavailable`, so a module could only tell the person the prompt
  couldn't be shown. It still refuses the write.

## 0.47.3

- Add a plain summary when queued requests make the SDK report degraded health
  instead of healthy, unless the module already provided a summary.

## 0.47.2

- Use the actual connection's claim binding for route opens and activity reads,
  including when a nonce-launched consumer reconnects after an in-place daemon
  upgrade. Managed routes opened with the default identity and with an explicit
  nonce have separate cache entries, even if they identify the same caller.

## 0.47.1

- Add `request_cancellable_with_reply` and `RequestReservation::send_with_reply`
  for framed or unframed unary requests sent once on an existing route, without
  reopening or resending. Both preserve the reply's binary flag, even when the
  request was not framed. Existing byte-only methods keep their signatures.

## 0.47.0

- Require `subc-transport` 0.19.0, the minor release for `subc-protocol` 0.39.

## 0.46.0

- Require subc-protocol 0.39.0, whose `HealthReport` gains optional
  `summary` (set it with `HealthReport::with_summary`). `HealthProbeResponse`
  gains `summary`. Code that builds either with a struct literal needs the new
  field or `..HealthReport::ok()`.

## 0.45.2

- Make the daemon-backed policy timeout test wait for provider receipt before advancing the deadline.

## 0.45.1

- Update workspace dependencies for the new protocol and control wire releases.

## 0.45.0

- `ServerDescription` gains `disk`, the daemon's data-volume status from
  `server.describe`, and becomes `#[non_exhaustive]`, so later fields are not
  breaking. Minor release: code that builds a `ServerDescription` with a struct
  literal no longer compiles; read it from `server_describe()` instead.

## 0.44.5

- Require subc-control 0.45.0, which can decode the daemon's disk status.

## 0.44.4

- Require subc-control 0.44.0 and accept additional daemon description
  metadata.

## 0.44.3

- Add `ModuleHandle::daemon_ops`, the control ops listed in this connection's
  HELLO_ACK. During a resume it already names the replacement daemon's ops,
  before anything is sent on the new connection.
- Add `ModuleHandler::check_resume`, which runs on a resumed connection before
  anything is sent. Returning `ResumeRefused` closes the new connection unsent
  and ends the session as a failed resume does (`on_connection_end` gets
  `Eof`); `resume_scope_sync` and `on_reconnected` don't run.

## 0.44.2

- Add `ModuleHandler::on_project_config_state` to distinguish named project
  configuration states from user-settings states. The default forwards to
  `on_config_state` for compatibility.

## 0.44.1

- Add `ModuleHandler::on_upgrading` with a monotonic reconnect deadline so
  modules can pause local work and hold incoming calls before the daemon
  switches over. On resume, the SDK waits for the hook before syncing scopes
  or calling `on_reconnected`.

## 0.44.0

- Preserve structured refusal data in `ScopeCallError::Refused.detail` for
  both daemon refusals and SDK refusals during an announced upgrade. Use
  `is_daemon_upgrade()` to identify calls safe to resend after reconnecting.
  Add `..` or the `detail` field to existing `Refused` patterns.

## 0.43.1

- Stop new local and TCP consumer dials, including reconnect attempts, once the
  process's SDK registration owner receives a non-accepting drain notice or a
  `module.drain_ready` acknowledgement. Existing consumer routes can finish
  their work. Dials remain available during the accepting phase, and the drain
  fence does not apply to live daemon upgrades.

## 0.43.0

- Use `CallError::is_route_dead()` and `SubscriptionEnd::is_route_dead()`
  instead of passing absent flags to `is_established_route_dead`. Established-route
  Error frames classified as route-dead now return `CallError::RouteDead(Box<ErrorBody>)`
  or `SubscriptionEnd::RouteDead(ErrorBody)` with the original body, instead of
  `CallError::Module` or `SubscriptionEnd::Error`.
  Update exhaustive matches on `CallError` for the new variant. Existing retry,
  eviction and proven-non-delivery (`NotSent`) behavior is unchanged.
- The supervised Windows delivery test now requires a pipe nonce and verifies
  that the daemon did not put a copy in the module's environment. The reader
  still supports older daemons.

## 0.42.1

- Add `RequestCtx::push`, which sends a Push on the request's correlation without ending the call, for tool-provider call keepalives. It refuses with the new `SubcModuleError::RequestEnded` once the request was cancelled or its terminal frame was queued.

## 0.42.0

- Expose the accepting marker through `ModuleHandler::on_draining_notice` and add `ModuleHandle::drain_ready`.
- Minor release: moves to subc-control 0.43, whose types this crate exposes, so a client pinned to subc-control 0.42 must move both together.

## 0.41.16

- Require subc-control 0.42.10 for the new `unstamped` field on settings plan views.

## 0.41.15

- Add opt-in live daemon upgrades for supervised primary modules on Linux and
  macOS. New sends are fenced while old requests can still resolve. Data handlers
  can finish after disconnect, but their old replies are discarded.
- Resume on the local socket with the same module handle. Use `resume_scope_sync`
  to send the full scope set before any other frame and `on_reconnected` to
  rebuild connection-local state while configuration delivery and dispatch run.
- Decode the optional live-upgrade wire members even without opting in. Require
  subc-control 0.42.9, subc-os 0.1.54 and subc-protocol 0.37.9.

## 0.41.14

- Add owner-local `SubcConsumer::config_revert`, which restores files covered
  by a pending plan without overwriting newer edits. Require subc-control 0.42.8 and subc-os 0.1.53.

## 0.41.13

- Add `SubcConsumer::config_status` to read configuration protection and its
  diagnostics over an owner-local connection.

## 0.41.12

- Add `ModuleHandler::on_project_config_error` to report which project's refresh
  failed. Modules without an override still receive `on_config_error`.

## 0.41.11

- Return the daemon's route-open refusal immediately when `detail.expected_back`
  is boolean `false`. Require subc-protocol 0.37.7.

## 0.41.10

- Expose the optional project settings file `layer` and `path` in watch rows.
  Require subc-control 0.42.6 and subc-config 0.1.5.

## 0.41.9

- Add `SubcConsumer::config_watch_projects` to opt in to project settings rows.
  Document settings capability discovery for modules on older daemons.
- Require subc-control 0.42.5.

## 0.41.8

- Add `ModuleHandle::refresh_project_config` to fetch a named project's settings.
  The SDK sends no `config.applied` for views without a delivery attempt. Require
  subc-control 0.42.4 for the project settings wire types.
- Wait up to 15 s, not 3 s, for a control reply in the real-daemon tests.

## 0.41.7

- Adopt subc-config 0.1.2 for tagged-union defaults and optional credential references.

## 0.41.6

- Restarted processes apply the delivered settings first, and the recovery view
  only if that is refused.

## 0.41.5

- Build with subc-control 0.42.3 and subc-protocol 0.37.5. Existing watch calls
  still request only user rows.

## 0.41.4

- Expose pending declaration metadata and acknowledge connection-local catch-up
  of last approved active settings.

## 0.41.3

- Supersedes the unpublished 0.41.2 settings client before its first release.
- Expose optional settings file diagnostics through typed module, show and watch replies; require subc-control 0.42.1.

## 0.41.2

- Require subc-control 0.42.0 for typed configuration settings reads and edit plans,
  and subc-os 0.1.42, released alongside.
- Add typed consumer calls for configuration settings reads, edit plans, pending
  plans and apply, plus a watch subscription with explicit terminal outcomes.

## 0.41.1

- Exit with a failure status when an inherited registration connection ends
  without a daemon GOODBYE, so the supervisor restarts the module instead of
  leaving it stopped. Run the connection-end hook before exiting as before.

## 0.41.0

- Expose registration-channel adoption and a `ClaimMinter` seam for modules that
  run their own loop. After authentication and an accepted nonce-free HELLO,
  install the minter before opening consumers to use the same self-claim binding
  as `serve`. Missing channels retain the legacy nonce path; duplicate adoption
  or owner installation refuses, and adopted consumers never fall back to a nonce.
- Expose `peer_build` in bind peer facts and through `RouteBindRequest::peer_build()`.
  Targets declare `peer-build/v1` to receive the daemon's honoured production
  phone build fact; legacy binds leave it absent. Require subc-protocol 0.37.2.
- Add `ModuleHandle::scope_watch` and `ScopeSubscription` with initial states, typed terminal pushes, bounded registration-side stream dispatch and cancellation on drop. Preserve daemon refusal codes and end streams on connection loss; use the registered connection because a separate consumer connection cannot describe or watch scopes. Raise the control dependency to 0.41.

## 0.40.3

- Register supervised re-exports under the owner's reserved prefix with exact-id
  prefix claims, waiting for the owner channel and failing closed on mint errors
  other than `claim_prefix_refused`.
- Preserve prefix-child catalog updates while refusing owner-only operations and
  consumer connections; legacy re-exports send the owner's nonce without claiming
  its nonce provenance.

## 0.40.2

- Reserve the inherited registration channel and launch nonce for the launched
  module id. Re-exported modules register over the connection file, regardless of
  serve order, without a channel claim or launch nonce. Report a duplicate serve
  of the launched id with an error naming that id. A re-export's provenance no
  longer claims the launch's nonce source.

## 0.40.1

- Add defaulted `ModuleHandler::control_ops` and `on_control_request` hooks for
  module-served channel-0 control requests, including protocol-tagged
  `consent/v1` bodies. Validate declarations before HELLO and advertise each op.
- Run up to 16 extra control handlers independently of route, health and config
  traffic; refuse overload with `resource_exhausted`. Deliver per-request CANCEL
  and disconnect signals, discard cancelled replies, and preserve typed wire
  errors. Existing module handlers require no changes.

## 0.40.0

- Dependency-only breaking upgrade to control 0.40: public re-exports, activity,
  catalog, supervisor and consumer APIs expose its types. Upgrade direct
  control dependencies together; wire behavior is unchanged.

## 0.39.1

- Preserve legacy launch-nonce source diagnostics in HELLO provenance when an
  supervised module registers over its private channel with the configuration
  gate unstamped. The nonce
  itself remains absent from channel HELLOs; channel authority is unchanged.

## 0.39.0

- **Rust migration:** `RouteCloseReason` adds `AuthorityChanged` and is now
  non-exhaustive. Add a wildcard match arm; the new reason is reopenable.
  Adopt protocol 0.37, control 0.39 and transport 0.18 public types together.
- **Breaking for modules that adopt the registration channel:** once a process
  has adopted the daemon's registration channel, its consumer connections are
  bound to the module by a claim, and any call that sets
  `CallOptions::consumer_identity` is refused before it is sent ("consumer
  identity conflicts with connection binding"). Remove those overrides before
  adopting; the connection's own identity is used instead.
- Add optional `ModuleHandler` configuration hooks to declare, review immutable
  changes, apply complete views and observe delivery or refusal state. Adoption
  occurs only when serving, not when constructing a handler or merely declaring
  a schema. Existing handlers send no new operations. A legacy file reader is
  called only when the daemon does not advertise `config.gate`.
- Preserve the last active view on gated/refused delivery and expose typed
  no-approved-configuration availability on a first refusal. Connection-bound
  ACK/NACK and retries of application reports while the daemon finishes securing
  the approved generation keep configuration work off the reader's health,
  drain and stop paths. Rollback delivery uses approved retained bytes; changed
  programs still require renewed approval by the daemon.
- Use the inherited private registration channel for supported supervised
  launches and expose bounded claims for helper/provider identities. Upgrade
  module SDKs and opt in to channel support before stamping; stamped script
  entry points are refused. The gate ships with the stamp off and unstamped
  installs behave as before.
- Expose catalog subscriptions and optional route-target/caller authority
  metadata. Discovery is not authorization evidence; unknown wire close reasons
  are retained and treated conservatively. The configuration sample now reviews
  absent and unchanged fields under a closed schema.

## 0.38.6

- Expose the daemon's optional `route.closed` terminal flag through
  `CallError::terminal()` for `OutcomeUnknown` and `NotSent`. Older daemons and
  client-side route ends report `None`. Close reasons and automatic reopen
  classification are unchanged: restart and reload remain `MayReopen`.

## 0.38.5

- Add `ServeOptions::serve_from_env_with_handle` and `ServeOptions::serve_with_handle`
  to obtain a module handle before callers bind while preserving a custom stop
  handle and writer drain timeout. A requested stop before registration completes
  returns `Ok(None)` rather than an error. The free serving functions are unchanged.

## 0.38.4

- Add `ModuleHandle::update_role_declarations` for daemon 0.44.9 or later. Gate sends on HELLO_ACK advertisement, replace or clear the whole map, and preserve typed daemon refusals. Require protocol 0.36.3 and control 0.38.3.

## 0.38.3

- Add typed `ModuleHandle::route_authorize` on registered module connections,
  gated by the daemon's advertised operation. Judgments about the route,
  including authorization refusals, are returned as values. Daemon call refusals,
  including `route_authorize_not_permitted` for an asking module that may not use
  the operation, remain `ScopeCallError::Refused` with their code and message.

## 0.38.2

- Route and handle closes are now cancel-safe: dropping a close during a drain or
  writer-capacity wait still settles pending requests and queues exactly one
  GOODBYE. Abandoned closes use the connection's ordered retirement queue and keep
  the channel occupied until GOODBYE is queued or the connection dies.

## 0.38.1

- Route closes now wait for writer capacity before returning, so callers may release
  per-route budget without leaking a daemon route when the writer queue is full.
  Deadline-retired routes also retain their GOODBYEs in order until queued; both
  paths keep the channel occupied until teardown is queued or the connection dies.

## 0.38.0

- Add `CallOptions.scope` for every managed call, including cancellable calls,
  framed uploads and binary replies, and `SubscribeOptions.scope` for managed
  watches. `CloseRouteOptions.scope` closes only the matching cached route.
  Scoped calls and watches share the existing cache,
  keyed separately by owner, ref and epoch. Scope refusals and route closure use
  the same retry and delivery guarantees as unscoped calls. A later call after
  a scope-related close opens a fresh route; the daemon refuses it as
  `scope_ended` for an old epoch or `scope_not_live` if the ref is gone, without
  a client-side tombstone. Closing a watch's scope ends the watch rather than
  automatically reopening it under another selector.
- **Rust migration:** exhaustive `CallOptions`, `SubscribeOptions` and
  `CloseRouteOptions` literals must add `scope: None`
  (or the desired selector). Callers using `..Default::default()` change nothing.
  `open_route` rejects a scope in its options: use `open_route_scoped`, whose
  explicit selector must agree with any selector in the options. Already-open
  handle requests, watches, handle closes, reserved sends and one-shot
  admission-facts opens reject a scope in their options rather than silently
  ignoring it. There is no wire change.

## 0.37.0

- Adopt control 0.38's extensible supervisor resource and reload-verdict types. This is a breaking Rust dependency upgrade because the SDK re-exports control types and returns them in public supervisor responses. Use their `new` constructors and `with_*` builders instead of external resource struct literals; the new root-only `tree.own` remains optional on the wire.

## 0.36.0

- Adopt the coordinated protocol 0.36 scope-type dependency family. **Rust migration:** add a wildcard arm to any `ScopeKind` match; `ScopeKind` is now non-exhaustive and includes `Federated`. Existing wire traffic to non-declaring providers is unchanged.

## 0.35.0

- Expose `AgentCommandsError::is_retryable`, sharing declaration refusal classes with the protocol. Retries use fresh correlations and, for a closed queue, a current supervised connection; the SDK does not retry automatically.

- Add ModuleHandle::agent_commands with typed unsupported/refused outcomes that leave the module connection open. Return daemon and agent-command resources with supervisor lists. Adopt the breaking protocol/control/transport types exposed by the SDK.

## 0.34.3

- Require protocol 0.34.5 and control 0.35.1, exposing the additive optional display name through the re-exported `CatalogEntry`.

## 0.34.2

0.34.1 was tagged in the repository but never published; its change ships here.

- Report a request whose pending reply channel closes without a result as
  `OutcomeUnknown` (cause `CompletionFailed`), not as `NotSent` with
  `never_forwarded() == Some(false)`. The request may already have been
  written, so `NotSent` was misleading for callers that treat it as safe to
  send again.

## 0.34.0

- Keep channel-0 route polls outside data admission, and release retained slots
  when a response deadline retires a route so a hung request cannot block GOODBYE.
- Preserve pre-dispatch cancellation when route capacity is immediately
  available, and send at most one CANCEL per correlation when its deadline
  follows an explicit cancellation.
- Clarify that `CallOptions.route_retry_deadline` includes the first open attempt;
  zero permits no open, not one attempt without retries.
- Adopt subc-control 0.35.0 and opt in to route credit refusals. Negotiated routes
  gate requests and watches locally, retaining slots until a wire terminal or
  route close. Trusted daemon-origin `route_busy` refusals retry on the same
  route while retaining their slot; exhausted refusals are never forwarded.
  Older daemons keep their existing behaviour.

## 0.33.4

- On Windows, operator-app discovery uses only
  `<profile>\AppData\Local\cortexkit\run\subc-connection.json`, where
  `<profile>` is the profile folder Windows records for the account
  (`subc_os::profile_dir()`), never a folder derived from the environment. The
  daemon attempts to publish that file when its connection file falls back to
  the temporary directory. So, with no environment input, both connect
  functions work on Windows when that file was published:
  `connect_operator_app` also needs the named pipe the file advertises, and
  `connect_operator_app_plain` uses its TCP endpoint. A daemon whose only
  connection file is at a custom location isn't found. A failed profile lookup
  is a path-resolution error.

## 0.33.3

- `SubcConsumer::connect_operator_app_plain` opens the desktop operator app's
  plain connection. It selects the installed daemon's connection file with the
  same policy as `connect_operator_app`, then connects to the file's TCP
  endpoint instead of its Unix socket or named pipe. The daemon recognises the
  operator app only over its socket or pipe, so this connection never carries
  the `operator_app` stamp and can't skip confirmation: its privileged requests
  follow the daemon's configured policy like any other client's. It reads no
  environment variable for discovery or consumer identity, including after
  reconnect, and never falls back to the local endpoint.

## 0.33.2

- `BindDecision::reject_with_detail` rejects a route bind with an error body
  that carries `detail`, for refusal codes that define machine-readable
  fields, such as `bind_busy`'s `reason` and `retry_after_ms`. The daemon
  relays the code, message and detail object to the opener. `BindDecision::reject` keeps its
  detail-free bytes.
- Require subc-protocol 0.34.3, so managed calls retry a `bind_busy` refusal
  within their route-open deadline.

## 0.33.1

- `RouteBindRequest` gains `peer`, the daemon's facts about the connection
  that opened the route, decoded from the same bind body. A module served
  through `serve` couldn't see them before.
  - `observed_peer` arrives when the module's manifest lists
    `observed-peer/v1`, possibly as `unobserved`.
  - `operator_app` arrives when the manifest lists `operator-app/v1`, the
    daemon's operator-app policy for the platform is on, and the daemon
    recognised the connection as an operator app. It records recognition,
    not authority. Released daemons keep that policy off, so they don't send
    it yet.
  - If the peer keys don't decode, both read as absent, a warning is logged,
    and the bind still reaches `on_bind`.

  `RouteBindRequest::with_peer` sets synthetic facts for handler tests, and
  the test stand-in's `bind_route` writes them where the daemon does, without
  the daemon's gates.

## 0.33.0

- Breaking: route opens send project-free protocol 0.34 identities. For these openers, project attribution comes from the admitted session scope stamp.
- The local version policy refuses route opens with `CallError::DaemonTooOld` (`daemon_too_old`) unless the connection-file version is an exact numeric `major.minor.patch` version at least 0.39.0. Older and unrecognized versions, including prerelease and build suffixes, are refused before the attempt is queued for writing. The version is retained from the connection-file information used for the authenticated connection; the handshake authenticates the daemon ID, not the version metadata.
- Bind readers ignore legacy project fields. The serve helper does not declare `bind-no-project/v1` for modules; each module opts in after migrating its project reads.

## 0.32.20

- Once a request has been handed to the writer, a missing pending entry is not proof that it was never written: a reply (`settle_pending`), a connection drop or `close_sync` may have removed it and still be settling it. At the reply deadline or consumer close in that gap, the call now returns outcome-unknown instead of not-sent with `never_forwarded`, so the SDK no longer retries a request the writer may have written, and callers no longer see it reported as never forwarded. If the waiter finds the entry still present and not written, the call keeps its not-sent result. On close this is conservative: an unwritten entry that `close_sync` already drained also reports outcome-unknown.

## 0.32.19

- Add `SubcConsumer::describe_connection` and non-exhaustive `ConnectionFacts` with local transport and operator-app accessors. Only the older daemon's unknown-operation refusal maps to `Ok(None)`; other errors propagate. Requires subc-control 0.33.5.
- Add typed `SubcConsumer::app_open`, returning `AppOpenReply` (including future statuses) or non-exhaustive `AppOpenError` with open-string daemon refusals and transport errors. The `app-open-v1` samples are generated from the daemon handler for desktop launchers.

## 0.32.18

- Retire a cached route when an accepted managed call reaches its response deadline. Return the same outcome-unknown error without resending; the next call opens a fresh route even if the connection's Ping still succeeds. Calls already pending on that route still receive their replies and settle normally. Queue a best-effort route GOODBYE when the retired route drains or the consumer closes, and WARN once with target, channel, epoch and pending count, never request bodies. Caller cancellation and unsent flow-control deadlines do not retire routes. A module slower than a call's deadline still makes that call return outcome-unknown, and the next call opens a fresh route.

## 0.32.17

- Expose `consumer::trusts_daemon_origin` and `consumer::is_daemon_refusal_before_forward` for clients with their own frame relay. The same classifier used by managed calls proves only a single attempt: `module_reloading`, `unknown_channel` or `stale_route_epoch`, labelled `DAEMON_ORIGIN` by an authenticated daemon at least 0.37.15. Unknown versions and unlabelled errors prove nothing. Callers must keep the authenticated connection's version and establish non-delivery for every attempt before replaying a whole call or reporting that nothing was sent.

## 0.32.16

- Fix operator-app connections missing a running macOS daemon whose launchd plist sets `XDG_RUNTIME_DIR` to the production home-directory runtime location. The macOS resolver in 0.32.15 searched only Darwin's temporary directory, so it could not find that connection file. Add public `operator_app_candidates()`: macOS tries the password-database home's `.local/share/cortexkit/run/subc-connection.json` before the Darwin temporary file; Linux tries `/run/user/<uid>/subc-connection.json` before the password-home rung. This follows ordinary discovery without its environment rungs and requires subc-os 0.1.25; no environment variables are read, including `HOME`.
- On every operator-app connection attempt, including reconnects, choose the first existing candidate passing the owner check and use only its local endpoint, without TCP fallback. Keep `operator_app_path()` source-compatible: return the first existing candidate, or the first candidate if none exists. Windows retains its typed `OperatorAppPathError`; implicit consumer identity remains disabled.

## 0.32.15

- Add `SubcConsumer::connect_operator_app(options)` for the desktop operator app. It resolves the standard installed daemon path from OS facts only, never reading `SUBC_CONNECTION_FILE`, `XDG_RUNTIME_DIR`, `HOME`, `TMPDIR` or other environment variables for discovery. It uses the same owner-checked connection-file reads on every attempt (including reconnects), Unix socket or Windows pipe transport and no-TCP-fallback policy as `connect_local`.
- Operator-app consumers never consult `SUBC_MODULE_ID` or the launch-nonce accessor for implicit request identity: route opens, route closes and activity query/subscription reads omit it. Explicit `CallOptions`/`CloseRouteOptions` consumer identities remain honoured. The policy is private per-consumer state; no public struct fields or enum variants change. All existing connection constructors and discovery keep their existing environment-aware behavior.
- Add the public `operator_app_path()` resolver and `OperatorAppPathError` in subc-client-rs. Require subc-os 0.1.24 for its safe macOS `darwin_user_temp_dir()` wrapper; subc-transport remains at 0.14.1, and both client and transport continue forbidding unsafe code. Standard installed paths come from Darwin's `confstr(_CS_DARWIN_USER_TEMP_DIR)` plus the kernel uid on macOS and systemd's `/run/user/<uid>/subc-connection.json` on Linux. Custom daemon environment overrides are not discovered. Windows returns an existing `ConsumerError::ConnectionFile` containing the typed `OperatorAppPathError`: the installed daemon's directory and filename are selected from environment variables, so a known-folder API cannot reproduce the path without guessing.

## 0.32.14

- Add `ModuleHandle::set_ready(bool)`, using the existing `catalog.update` ACK, typed-error and timeout path. It resends the current provider roles and preserves the capability declaration; existing catalog methods still omit `ready`. The handle remembers registered roles and acknowledged replacements in send order. If roles cannot be known (an update is in flight, or a prior update was cancelled, timed out or had an invalid reply), readiness changes return the existing `CatalogUpdateError::Protocol` without sending; a successful explicit catalog replacement recovers from an uncertain result. No public struct fields or enum variants change.
- Reach the handle through `serve_from_env_with_handle` / `serve_with_handle`, or `RequestCtx::module_handle()` inside handlers. Start serving immediately after registration with `.ready(false)`, do slow startup work separately, then await `set_ready(true)`. Health and stop handling stay live during warmup.
- Requires **subc-daemon 0.20.3 or later**, the first daemon release accepting readiness in `catalog.update`; subc-daemon 0.38.x also supports it. A false-to-true update enables new binds; setting false again makes new opens return retryable `module_warming` while existing routes continue working.

## 0.32.13

- Add `SubcConsumer::connect_local(path, options)` and `connect_default_local(options)`. Existing `connect` and `connect_default` stay on TCP with unchanged handshake and frames. Local constructors read the current `local_endpoint` from the owner-checked connection file on every initial or reconnect attempt, use the Unix socket or Windows pipe only, and never fall back to TCP. An absent key returns the existing `ConsumerError::NoEndpoint`; connect failures remain `Connect` with their local endpoint and I/O error. `NoEndpoint` now displays "has no endpoint for the requested transport" for either transport. Require subc-transport 0.14.1 for its endpoint-aware reader.
- `ConsumerOptions` retains its existing fields and `ConsumerError` its existing variants, preserving full struct literals and exhaustive matches. The existing `confirm_operation` (since 0.32.8), `confirm_enrollment` (since 0.32.9) and `confirm_operator` APIs remain unchanged, including their shared deadline and withdrawal paths.

## 0.32.12

- A `module_reloading`, `unknown_channel` or `stale_route_epoch` carrying `FLAG_DAEMON_ORIGIN` now proves non-delivery only when the connection's daemon is 0.37.15 or later, the first release that strips the flag from module frames. The version is the `daemon_ver` in the `ConnectionInfo` the handshake authenticated against: the handshake proves that file's `daemon_id` belongs to the connected daemon, though its proof does not cover `daemon_ver` itself. Before 0.37.15 the data-plane proof is never claimed: even marked refusals count as possibly forwarded, and final refusals remain `CallError::Module`. Unrecognized version strings (including pre-release and build suffixes) are also untrusted. The existing resend and eviction policy is unchanged.
- A managed call that encounters a stale route handle after an earlier attempt was sent now returns typed `NotSent(BeforeQueue)` with the whole-call `never_forwarded()` result and the stale handle in its message. A stale handle on the first attempt is unchanged. Writer-capacity timeouts classify pending entries by writer acceptance, preserving `OutcomeUnknown` if an entry was accepted. No public signatures or enum variants change.

## 0.32.11

- Add the non-exhaustive `NotSentCause` and `CallError::not_sent_cause()` for every crate-built `NotSent`, preserving route-open refusal bodies and route-close reasons. `CallError::never_forwarded()` reports whether **all** attempts of a managed call are proven not forwarded, not just its final attempt. A data-plane `module_reloading`, `unknown_channel` or `stale_route_epoch` proves non-delivery only with `FLAG_DAEMON_ORIGIN`; unmarked replies (including older daemons' replies) remain conservative. Both accessors return `None` for other error variants and externally constructed untyped `NotSent` sources.
- A final daemon-marked data-plane `module_reloading`, `unknown_channel` or `stale_route_epoch` now returns `CallError::NotSent` with `DaemonRefusedBeforeForward { code }`, instead of `CallError::Module`. Callers matching `Module` for those codes must also handle `NotSent`, but only daemons marking their errors produce this category change. Without the flag the original `Module(body)` is preserved. The existing single-resend and eviction decisions are unchanged, as are sent calls that lose their route (`OutcomeUnknown`). No existing public signatures or `CallError` variants change.

## 0.32.10

- Add `OperatorConfirmError::PresenceUnsupportedPlatform`, returned when the daemon answers `operator_presence_unavailable` with `detail.reason` `unsupported_platform`: it has no operator prompt on this platform (today Linux) and showed none. Before, this came back as `PresenceUnavailable`, the same variant as a failed or timed-out prompt, a dropped connection or an unknown reply, so a module couldn't tell "no prompt exists here" from "the prompt broke". Every other `operator_presence_unavailable` reply is still `PresenceUnavailable`. Like every variant, the new one refuses the write by default; a module may treat it differently only where its owner has ruled that a confirmation typed by a person in a local app counts on such a platform. The enum is `#[non_exhaustive]`, so this is additive.

## 0.32.9

- Add `ModuleHandle::confirm_enrollment(summary, caller_route)`, which sends the same `operator.confirm` request as `confirm_operator` with `kind: "enrollment"`, sharing its 290-second deadline, withdrawal-on-drop and error mapping. The daemon never approves an enrollment without an operator prompt, though it may still refuse one before prompting; a daemon built against subc-protocol before 0.33.5 ignores the kind and treats it as a plain `confirm_operator` request.
- Require subc-protocol 0.33.5, the first release with `OperatorConfirmKind`. 0.32.8 already used that type while still declaring 0.33.0, so it failed to build against an older locked 0.33 release.

## 0.32.8

- Add `ModuleHandle::confirm_operation(summary, caller_route, operation)`, which sends the same `operator.confirm` request as `confirm_operator` with `kind: "operation"` and the operation name set, sharing its 290-second deadline, withdrawal-on-drop and error mapping. An empty operation name is refused locally as the new `OperatorConfirmError::OperationInvalid` without sending. Any other name is sent as is; a name the module did not declare in its manifest `confirm_operations` still prompts, and `Ok(())` authorises only this one write.

## 0.32.7

- Add two-step sends on an open consumer route: validate bytes with `RequestBody::new`, await `SubcConsumer::reserve` outside a caller-owned database transaction to acquire route credit, writer capacity and a correlation id, then call synchronous, infallible `RequestReservation::send` inside the transaction that records the send. The returned `PendingReply` uses the same results and errors as `SubcConsumer::request`. Dropping an unsent reservation releases its resources and sends nothing; a request queued after its route closes is skipped by the writer, never written to the wire. Queuing is not delivery: a connection-loss error cannot establish whether the module saw the request, so callers must include their own idempotency key in the body for safe retries. Existing public signatures are unchanged.

## 0.32.5

- Tests only: removed a source-shape test of the TCP connector; the real IPv4, IPv6 and localhost connector tests remain. No behaviour change.

## 0.32.4

- Treat a daemon reset after a validated HELLO_ACK as a connection end even if the module's `on_hello_ack` callback is still pending. Serving returns `Ok` and calls `on_connection_end(Reset)` once, instead of sometimes returning a raw frame I/O error. Disconnects before a valid HELLO_ACK remain registration errors. Reader and writer paths now share the reset/abort/broken-pipe classifier; a late flush disconnect after EOF, GOODBYE or a module stop still preserves the first connection-end reason. Frame I/O errors no longer repeat the `frame I/O error:` prefix. No API change.

## 0.32.3

- A module that ends its own daemon connection now closes it in order, so the daemon reads the module's GOODBYE and then a clean EOF instead of a connection reset. Before, the module dropped its socket while frames the daemon had sent after the stop were still unread, and closing a TCP socket with unread data makes the OS send a reset. On Windows the daemon's read then failed with `ConnectionReset` (10054) before it saw GOODBYE; Linux passed only by timing. After the last frame is flushed, serving now shuts down the socket's sending side and keeps reading and discarding until the daemon closes, bounded by the existing writer drain budget, so a daemon that never closes cannot hold a stop past that budget. This applies to a `ModuleStopHandle` stop (during or after the handshake), an internal close and a module-side error. When the daemon ended the connection (EOF, GOODBYE or a reset), nothing is drained. A test stand-in daemon that keeps its end open after the module closes now holds `serve` until the drain budget; close the stand-in's end, as a real daemon does, to end it at once. No API change.

## 0.32.2

- Keep invalidated consumer routes readable until their last pending call or subscription settles, or the daemon closes the route. New calls open a fresh route, but sibling calls still receive their own drain refusals or real replies on the old route. Only a call that receives a not-forwarded refusal resends, within its existing retry budget and deadline. Once the old route's last call settles, including after a timeout, a dropped call or the connection ending, release what the client kept for it: the entry that routes the daemon's frames for that route to its calls, and the table of requests the module may send back on it.

## 0.32.1

- Version 0.32.0 was never published, because the main branch failed CI before release. This release carries every 0.32.0 change below, plus the daemon-disconnect fix.

## 0.32.0

- **Breaking:** `SubcModuleError` is now non-exhaustive. Add a `_` arm anywhere an existing module matches it exhaustively. `serve` now sends a fixed, redacted correlated `internal` error and returns `SubcModuleError::HandlerPanic` on a request-handler panic, rather than silently losing the reply and continuing to serve. A terminal reply that cannot be queued also fails the connection.
- After the module handshake completes, a daemon disconnect ends serving cleanly on every OS: read reset/abort or a writer disconnect while the reader is still open calls `on_connection_end(ConnectionEnd::Reset)` and returns `Ok`, just as EOF calls the hook with `Eof`. Windows can report a killed daemon as a reset where Unix reports EOF; a module wanting a different exit code for an unannounced end decides in its hook. Disconnects before HELLO_ACK remain handshake errors. GOODBYE and module stop remain orderly, and late-flush disconnects after an orderly end are ignored. After EOF, undelivered replies are logged once by count, without their contents.
- Connect using host/port pairs, supporting bracketed and unbracketed IPv6 as well as IPv4 and hostnames.
- Response and Error frames above the delivered-frame limit (header included) now become a small correlated `frame_too_large` Error with `{size, limit}` detail. Exactly-at-limit replies are unchanged; no body is truncated.
- Add `ServeOptions` with default/builders and a cloneable `ModuleStopHandle`. Create the stop handle before calling `ServeOptions::serve` or `serve_with` to cover connection establishment and the handshake. A stop finishes accepted handlers within the drain budget, sends GOODBYE and flushes; keep awaiting the serving future for teardown. The configurable writer/stop drain budget defaults to two seconds and should remain below the daemon's per-module stop budget (capped at 25 seconds). Existing free `serve*` signatures and defaults are unchanged.

## 0.31.1

- Add `SubcConsumer::supervisor_rescan_checked(preview, candidate, expect)`, which sends `supervisor.rescan_checked` and returns the daemon's `SupervisorRescanResult`. A preview sends the candidate config text and changes nothing; an apply sends the `expect` value from that preview. A preview is retried on transport failures like the other reads, while an apply is sent once. A daemon refusal comes back as `CallError::Module` with its code and message. No existing method changes.

## 0.31.0

- Minor bump because this crate re-exports subc-protocol types, and subc-protocol moves to 0.33.0 (`ToolCallRequest` gains the optional `output_refs` member, breaking for struct literals). Also takes subc-control 0.33 and subc-transport 0.14, which moved for the same reason. Move direct protocol dependencies together with the SDK. No other change.

## 0.30.13

- Add `SubcConsumer::call_framed_with_reply` and `call_framed_cancellable_with_reply`, taking an object head plus raw payload and returning `CallReply` with existing cancellation, deadline and retry semantics. Requests carry `FLAG_BINARY`; existing methods are unchanged.
- Add `RequestCtx::request_payload()` to decode flagged requests into an owned JSON head and borrowed unchanged payload, return `None` for unflagged requests, or a named `FramedBodyError` for malformed bodies. Handlers call it only on payload-declaring management operations and turn decoding errors into refusals before performing work. Tested with a 1 MiB NUL/non-UTF-8 payload through the real daemon.

## 0.30.12

- Add `RequestCtx::mark_binary_reply()` to declare a terminal `HandlerOutcome::Response` body as raw bytes with `FLAG_BINARY`. The mark is shared by clones of one request's context, never by other requests, and does not change errors or stream frames. Bodies are sent unchanged with or without the mark, and the delivered-frame size limit still includes the header. No `HandlerOutcome` variant was added.
- Add `SubcConsumer::call_with_reply` and `call_cancellable_with_reply`, returning a non-exhaustive `CallReply` with `body()`, `into_body()` and `is_binary()` accessors. Relays can preserve the terminal Response's binary declaration without guessing from its bytes. Existing body-only call APIs keep their signatures and behavior.

## 0.30.11

- Expose session folder/project through the re-exported scope record builders for scope sync/apply and scope stamps for bind readers. Requires subc-protocol 0.32.11 and subc-control 0.32.5.

## 0.30.10

- Use subc-control 0.32.4 and subc-protocol 0.32.10 so typed `catalog.list` responses decode the optional rich-UI descriptor and nonce-verification fact carried by the newer daemon. Older catalog replies remain valid with both fields absent.

## 0.30.9

- A served module can keep requests that are held for minutes from taking every handler slot. Until now every data request waited, in arrival order, for one of 64 slots and held it until its handler returned, so a burst of long requests left short ones queued behind them where the daemon could not see them. Implement the new `ModuleHandler::request_pools` and return `RequestPools::new().with_long_held(limit, classifier)`: the classifier gets each request's raw body before the request takes a slot and returns a `RequestClass` (`RequestClass::long_held()` or `RequestClass::default_pool()`, optionally `.with_op("label")`). Long-held requests then wait only for one of `limit` slots of their own, and the default pool's 64 slots stay free for everything else. The classifier runs on the connection's frame reader, so keep it a cheap peek at the operation name; a panic sends the request to the default pool. A module that does not implement `request_pools` keeps the single default pool of 64 slots.
- For every module: a request that has waited two seconds for a slot is logged once at WARN while it is still waiting, with its operation label (`<none>` when it has none), pool, the pool's slots in use and limit, and its route channel and corr; never its body. While the connection is open, a request cancelled while it waits for a slot is now answered `cancelled` at once, without running its handler, instead of after a slot frees. When the connection ends, waiting requests still end without a reply.
- `ModuleHandle::request_pool_snapshots` returns each pool's slots in use, limit, waiting requests and oldest wait (`RequestPoolSnapshot`). Health saturation is reported per pool; with a long-held pool declared each sentence names its pool (`request dispatch saturated in the long_held pool: ...`), and without one the wording is unchanged. Health checks still never wait for a slot.
- `RequestPool`, `RequestClass`, `RequestPools` and `RequestPoolSnapshot` are `#[non_exhaustive]`.

## 0.30.8

- Mark every held subscription request with `FLAG_SUBSCRIPTION` so module drains exclude it from their quiescence wait; ordinary requests remain unmarked.

## 0.30.7

- `ServerDescription` gains `config_path`, the config file the daemon reads as `server.describe` reports it (absent from older daemons and when the daemon's path is relative). Requires subc-control 0.32.3.

## 0.30.6

- Add typed `SubcConsumer` calls for the supervisor operations that had none: `supervisor_health`, `supervisor_health_probe` (complete metrics, which the cached view may replace with a size marker), `supervisor_provenance`, `supervisor_routes`, `supervisor_stderr_tail`, `supervisor_terminals`, `server_describe`, and the lifecycle requests `supervisor_restart` and `supervisor_set_enabled` (what `ck module restart|stop|start` send). Reads retry transport failures until the call deadline like `supervisor_list`; the lifecycle requests are sent once and never retried, since a request with an unknown outcome may already have acted. Refusals keep the daemon's code in `CallError::code`.

## 0.30.5

- `ModuleHandle::confirm_operator` distinguishes a daemon `detail.reason` of `backoff` as `OperatorConfirmError::Backoff { retry_after_ms }`, preserving the remaining cooldown when supplied. Other operator declines remain `Declined`.

## 0.30.4

- Expose capability-gated `ModuleHandle::scope_served_by` with an open answer and non-exhaustive reply; queries read only the registered owner namespace.

## 0.30.3

- `SubcConsumer::call` and `call_cancellable` now resend once after a data-plane ERROR `module_reloading`. The daemon answers a request on an established route with that code only while the module drains for a restart, reload or disable, and before forwarding it, so the module never received the request. The call evicts the cached route, reopens it (the open path already retries the `module_reloading` / `module_warming` refusals it meets until the replacement process registers) and resends, so a call that lands in a drain window succeeds on the new process instead of failing. The resend shares the existing single resend budget with `unknown_channel` and `stale_route_epoch` (a call never resends twice; a second refusal is returned as `CallError::Module`), happens only within the call deadline, and is skipped once the call is cancelled. `error_codes::is_established_route_dead` is unchanged, because other consumers map it to their own verdicts; the client checks `module_reloading` separately, in a private `is_data_plane_drain_refusal`. Subscriptions are unchanged.

## 0.30.2

- Require subc-protocol 0.32.6 and expose attribution-only `on_behalf_of_agent` through the existing `RouteBindRequest.scope.attributes` and `ScopeDescribeReply.scope.attributes` stamps. Bind handlers and describe callers receive it only when their manifest provides `scope-on-behalf-of/v1`; it is never agent authority, consent or a per-agent handle grant.

## 0.30.1

- Add `Subscription::ended()` and the non-exhaustive `SubscriptionEnd` enum to retain terminal Response bytes, module `ErrorBody`, route close reasons, connection loss, cancellation and event-channel backpressure. The independent, repeatable waiter does not consume the existing one-shot `closed()` future or read frames; `closed()` keeps its existing `Result<(), CallError>` behavior.

## 0.30.0

- Move to subc-control 0.32. Breaking because the re-exported `PendingReloadVerdict` gained the `spec` field; no other change.

## 0.29.3

- Add `SubcConsumer::request_cancellable` (open route handle) and `call_cancellable` (managed route with `CallOptions`), returning an explicit `CancelHandle` and the unary reply future. Cancellation sends at most one empty-body Cancel with the request's channel, epoch and correlation, without discarding a late Response body or hiding a provider Error. Dropping either value sends no Cancel; dropping the future removes its pending registration. `CancelOutcome` distinguishes settled requests, closed routes and lost connections. A cancelled managed call does not retry a dead-route refusal.

## 0.29.2

- Re-export protocol 0.32.2 scope builders for capability-gated idle-only replacement and connection-held presence. `scope_epoch_in_use` is terminal in the shared contract table.

## 0.29.1

- Expose the daemon's HELLO_ACK capability list through `ModuleHandle::daemon_capabilities` and `daemon_supports`. Scope owners should check `scope-bind-proof/v1` before setting `bind_proof_sha256`.

## 0.29.0

- **Breaking dependency upgrade** to subc-protocol 0.32. `ScopeSelector` is now `#[non_exhaustive]`: build it with `ScopeSelector::new(owner, scope_ref, scope_epoch)` and add a bind proof with `.with_bind_proof(Some(proof))`. `CallError::scope_bind_proof_refusal` returns `Required` or `Mismatch` for the two terminal refusals; neither is retried. Route cache keys tell different proofs apart without storing the proof text. A scope registered without a hash ignores the proof.

## 0.28.4

- Add `SubcConsumer::supervisor_list` and typed `SupervisorListResponse` so modules can read every configured module's enabled flag and supervisor state.

## 0.28.3

- Keep the daemon's route.open refusal when the retry deadline expires while a later retry is still waiting for its answer. Before, a refusal such as `module_warming` was dropped in that case, and the caller got only "route.open did not complete (request on channel 0 timed out at its deadline)" with no `route_open_refusal()`. This happened when a busy daemon answered the final retry a few milliseconds after the deadline. The error is now `NotSent` and carries the refusal, as it already did when the deadline expired between attempts.

## 0.28.2

- Let route options add validated consumer-capability declarations alongside reverse-request handler families. The merged, sorted list is forwarded to the provider bind and kept in the route cache identity; declarations such as `content/v1` remain unverified and grant no privilege.

## 0.28.1

- Add `ModuleHandle::record_activity`, checking `activity-ledger/v1` before sending and returning typed `ActivityRefusal` classifications with the daemon's original error body. Recording does not retry after timeout or connection loss because the append may already be durable.
- Add `SubcConsumer::query_activity` and `subscribe_activity`, preserving query entries, continuation cursor and head. Both fill the supervised consumer identity from the launch environment. `ActivitySubscription` yields durable entries and exposes cursor, lag and other daemon refusal codes through `ActivityStreamError`.

## 0.28.0

- **Breaking.** Requires `subc-protocol` 0.31, `subc-control` 0.30 and `subc-transport` 0.12; upgrade direct dependencies together with the SDK. Replace `ScopeStamp` literals with `ScopeStamp::new` and its `with_*` setters, and account for optional `call_mode` in raw bind constructors and exhaustive patterns. `RouteBindRequest` exposes `call_mode`, and the SDK re-exports `CallMode` and `CALL_MODES_CAPABILITY`. Providers must refuse `CallMode::Unknown` and declare `call-modes/v1` only when they read every bind's mode and handle all three known modes.
- When an older daemon omits `call_mode`, the SDK derives it from the bind's scope: a run is codemode, a flow is flow, and a plain or absent scope is classic. `with_scope` derives the same mode in provider tests; call `with_call_mode` afterwards to override it.
- Targets declaring `call-modes/v1` receive the run deadline in `ScopeStamp::expires_at_ms`; `scope_describe` also preserves it. Targets declaring only `agent-run-scopes/v1` or `flow-scopes/v1` still admit the matching non-delegating run or flow binds, but receive neither `call_mode` nor `expires_at_ms` so older readers continue to work.

## 0.27.2

- Use the shared Windows named-pipe accessor and its process cache for HELLO and route-open; Unix remains on the inherited descriptor.
- Require the corrected Windows pipe reader and add a real supervised-module test asserting both daemon-observed and HELLO-declared `pipe` sources. Environment fallback can keep registration alive without making a broken pipe pass this test.

## 0.27.1

- Expose module-declared bus events via the SDK's re-exported `CatalogEntry`, and verify SDK readback against a real daemon.

## 0.27.0

- Add `ModuleHandle::scope_apply(generation, upsert, end)`, returning `ScopeApplyReply`. It returns `ScopeCallError::NotSupported` without sending anything when the daemon does not advertise `scope.apply`; a daemon that does also accepts `expires_at_ms`.
- **Breaking.** Requires `subc-protocol` 0.30 and `subc-control` 0.29 (it re-exports `CatalogEntry`).

## 0.26.4

- Test-only: the tests' helpers (temporary directories, process-liveness checks, and copies of test programs under `ckdev-` names) now come from the published `cortexkit-test-support` crate, which other CortexKit repositories also use, instead of a private copy in this repository. No runtime change.

## 0.26.3

- Add the opt-in, tests-only `test-support` feature and `test_support::ModuleHarness`. Module tests can run their real serve handler over an in-memory stand-in daemon connection, bind routes, send requests, inspect replies and channel-0 traffic, and script each `operator.confirm` answer (confirmation, all four refusals with `detail.reason`, unknown operation, or silence). Use this feature only on a dev-dependency. Silence/deadline tests can use Tokio's paused clock without changing the production confirmation timeout.
- Add `serve_from_env_with_handle(manifest, handler)`, which uses `serve`'s argv, module-id environment and launch-secret handling but returns the live `ModuleHandle` and serve future. `serve` now delegates to it, so modules that need the handle do not have to copy private launch parsing.

## 0.26.2

- Add `ModuleHandle::confirm_operator(summary, caller_route)`, which asks the daemon to confirm with the person at the machine that one in-flight request may proceed (the `operator.confirm` control operation). It returns `Ok(())` only for a `confirmed` reply. Every error, including `Unsupported` from a daemon without the operation, means the module must refuse the write. It waits at most 290 seconds and never retries; dropping its future withdraws the request. Requires subc-protocol 0.29.4.

## 0.26.1

- A control request the module cannot decode, such as a `route.bind` whose scope stamp carries an attribute this SDK does not know, is refused with `invalid_request` on its own correlation id, and the module keeps serving. Before, the decode error ended the module's serve loop, so one such bind stopped the whole module and every repeat after its restart stopped it again.

## 0.26.0

- Takes subc-protocol 0.29.0 and the matching control/transport minor releases: `ToolCallRequest.preset` and `ScopeAttributes.flow_id` are optional wire fields, but this release is breaking for Rust struct literals. Move direct protocol dependencies together with the SDK.

## 0.25.3

- A caller waiting behind another caller's `route.open` for the same route keeps waiting across a reconnect instead of failing at once, so a reconnect never starts a second, competing open; a `close_route` issued during the lead caller's retry backoff still wins, and the discarded route gets GOODBYE.
- `poll_route` returns a daemon refusal as `CallError::Module` with the daemon's code, message and detail, instead of a generic send failure.
- `catalog_list` and `spawn_snapshot` pace their transport retries with the consumer's reconnect backoff, still bounded by the call deadline, so a connection file that fails immediately cannot spin the executor; closing the consumer cancels the wait.

## 0.25.2 — 2026-10-02

- Every module using the SDK's serve helper now answers `health.check` independently of data-request slots, even under request saturation. When all 64 slots are in use and the oldest queued request has waited more than two seconds, the helper reports at least `Degraded` and puts the slot count and wait age at the start of the detail. A module's own `Degraded` or `Failing` status is kept, its own detail follows the saturation note, and its metrics are unchanged. With free slots, its report passes through unchanged.

## 0.25.1 — 2026-10-02

- Add non-exhaustive `OutcomeUnknownCause` and `CallError::outcome_cause()` through typed error sources. Reply deadlines, writer failures, consumer closure, connection loss, route ends, and internal completion failures can be distinguished without matching `OutcomeUnknown` error message text. Existing error variants, message text, retry classes, and route-end reasons are preserved.

## 0.25.0 — 2026-10-02

- Add non-exhaustive `RouteEndReason` and `CallError::close_reason()` without changing existing error variants or retry classes. Reasons follow named channels, with module fallback only for legacy pushes lacking channels; reused channels clear their history.
- Breaking: `RouteCloseReason` gains the four scope variants, and the public control dependency moves to 0.27. Exhaustive reason matches must be updated. The error getter itself is additive.

## 0.24.0 — 2026-10-01

- Minor bump because this crate's public types come from `subc-protocol`, which moves to 0.28.0 (its `ToolCallRequest` gains an `origin` field; see that crate's changelog). A consumer that also depends on `subc-protocol` directly must move both together, or two incompatible copies of the protocol types would meet. Also takes `subc-control` 0.26 and `subc-transport` 0.9, which moved for the same reason.
- Breaking: `CallOptions`, `SubscribeOptions` and `CloseRouteOptions` gain `role_versions: Option<BTreeMap<String, String>>` (default `None`), sent on `route.open`, including admitted routes opened with options. It is part of the route cache key, so a legacy route and a versioned one to the same target are never shared. An empty map is treated as `None`. A daemon without `route-role-versions/v1` drops the field, and a malformed map fails the call as not sent with `invalid_request`.
- Breaking: `RouteBindRequest` gains `role_versions`, so a module built on this SDK sees the consumer's declaration in `on_bind`.
- Breaking: `RouteBindRequest` gains `scope: Option<ScopeStamp>`, the daemon's scope stamp copied from the bind unchanged, so a module served through `serve` can tell which session a route belongs to. Until now the SDK dropped it. `None` means an unscoped route or a daemon that predates scopes.
- Breaking: `RouteBindRequest` is now `#[non_exhaustive]`, so a later field is additive. Code outside this crate builds one with `RouteBindRequest::new(handle, target, identity)` and the `with_principal`, `with_consumer_capabilities`, `with_role_versions`, `with_admission_facts` and `with_scope` setters.
- New `RouteHandle::detached(channel, epoch)`: a handle that belongs to no connection, for building a `RouteBindRequest` in a module's own tests. Every operation on it that would reach a connection fails with the stale-route error (`SubcModuleError::StaleRouteHandle`, `CallError::StaleRouteHandle`, or `ReverseRequestRegistrationError::NotConsumerRoute`) and sends nothing.

## 0.23.7 — 2026-10-01

- Builds again on toolchains older than Rust 1.99. 0.23.6 replaced the deprecated
  `AtomicU64::fetch_update` with `try_update` and declared `rust-version = "1.99"`, because
  `try_update` does not exist before 1.99. The two counters now use a compare-exchange loop, which
  builds on every toolchain and is warning-free on 1.99, and the `rust-version` declaration is gone.

## 0.23.6 — 2026-10-01

- Builds warning-free on Rust 1.99, where `AtomicU64::fetch_update` is deprecated: the two counters
  use `try_update` instead. This release requires Rust 1.99 (`rust-version = "1.99"`); 0.23.7 lifts
  that requirement.

## 0.23.5 — 2026-10-01

- `ModuleHandle::scope_sync(generation, scopes)` registers the module's full scope set
  (`scope.sync`) and returns a `ScopeSyncReply` (`generation`, per-record `results` in request
  order, `ended`). `ModuleHandle::scope_describe(owner, scope_ref)` reads one scope's state
  (`scope.describe`) and returns a `ScopeDescribeReply` with every field of the daemon's answer
  (`status`, `scope_epoch`, `daemon_incarnation`, `owner_synced`, `owner_configured`, `scope`).
  Both reply structs are `#[non_exhaustive]`. Each call is gated on its own op in the
  HELLO_ACK's `subc_ops` and fails with `ScopeCallError::NotSupported` without sending anything
  when the daemon does not list it.
- New `ScopeCallError`. A daemon refusal is `Refused { code, message }` with the code exactly as
  sent, so callers match it against `subc_protocol::error_codes` (`SCOPE_SYNC_STALE`,
  `SCOPE_SYNC_NOT_AUTHORITY`, ...); `ScopeCallError::code()` returns it. A reply for a different
  op is `Protocol`. `ScopeCallError` is `#[non_exhaustive]`, so a later failure kind is additive.
- New `scope-owner` example: a supervised module that runs scope syncs and describes from a
  script, used by the real-daemon tests because only a daemon-launched module holds sync
  authority.

## 0.23.4 — 2026-09-30

- `ModuleHandler::on_draining(reason, deadline)` delivers the daemon's `module.draining` notice,
  which it sends before stopping a module (restart, reload, disable, swap, daemon shutdown). Until
  now the SDK dropped it. The hook runs on its own task, so pings and GOODBYE keep flowing while it
  works, and it is always called before the GOODBYE that ends the drain is handled. `deadline` is
  a wall-clock "no later than", never a grant. It has a no-op default, so existing handlers are
  unaffected. The trait docs describe how to hold a drain open until background work finishes (a
  `Busy` self-signal anchored to health gauges); the `echo-module` example declares one.
- A channel-0 push the SDK cannot decode is ignored, and the first on each connection is logged at
  warn through `tracing` (a new dependency); the connection stays up.

## 0.23.2 — 2026-09-30

- Add `SubcConsumer::open_route_scoped(target, identity, scope, opts)`, which opens (or reuses) a
  managed route admitted under a daemon scope, so a carrier can open its onward route for a
  session and the provider's bind is stamped with the scope. `ScopeSelector` is re-exported from
  `subc-protocol`; build its `owner` with `subc_protocol::Principal`. The managed route cache keys
  a scoped route by the whole selector (owner, ref and epoch): a route opened under one scope or
  epoch is never returned for another, and scoped and unscoped opens never share a route. After
  the route closes, the next call with the same selector reopens it under that selector.
- `scope_not_synced` and `scope_changed` refusals are retried within the call's deadline;
  `scope_ended`, `scope_not_live`, `scope_epoch_required` and `scope_not_carrier` end the call at
  once, with the code in `CallError::route_open_refusal()`. A `route.closed` push with any of the
  four `scope_*` reasons classifies as `RouteCloseDisposition::MustNotReopen`.

## 0.22.1 — 2026-09-29

- `ModuleHandler::on_connection_end(end)` reports how a served module's daemon connection ended:
  `ConnectionEnd::Goodbye` (a channel-0 GOODBYE, a planned stop), `Eof` (closed without one),
  `Reset`, or `Closed` (the module closed it through its `ModuleHandle`). `serve` still returns
  `Ok(())` for all four; the hook is called once, after in-flight requests are cancelled, and
  not when serving ends with an error. It has a no-op default, so existing handlers are
  unaffected.

## 0.22.0 — 2026-09-28

- `DEFAULT_ROUTE_RETRY_DEADLINE` is 90s instead of 30s. A module restart drains its routes (up to
  30s), waits for the old process to stop, then boots the new one; one measured restart kept
  routes refused for 62.5s. The retries still end at `CallOptions::timeout` when that comes
  first, and its default is still 30s, so a caller that wants to ride out a restart raises both.
- Retry delays are jittered ("equal jitter": half of each delay is kept, half is random), so
  routes refused together no longer retry in lock step. `RetryBackoff` is shared by route.open
  retries and reconnects, so reconnect delays are jittered too.
- At most `MAX_ROUTE_OPENS_IN_FLIGHT` (8) route.open requests are outstanding per consumer
  connection, matching the daemon's per-connection limit. Further opens, managed and admitted,
  wait their turn in order, and the wait counts against the same deadline as the open.
- When the retry deadline runs out, `CallError::route_open_refusal()` is the most informative
  refusal seen during the retries instead of the last one: `module_reloading` / `module_warming`
  first, then `delegation_not_registered`, then admission pressure (too many binds in flight),
  then anything else. The error stays `NotSent`. Its message names the refusal's `detail.reason`
  when present, and the most recent refusal after it when that differs.
- Fix a served module that never exited after a channel-0 GOODBYE (for example on
  `supervisor.restart`) until the daemon's stop budget killed it. Requests still in flight held
  the writer open. When the connection ends for any reason (GOODBYE, EOF, reset, close), every
  in-flight request's cancellation token is now cancelled, and requests still waiting for a
  handler slot are dropped.
- The serve future now waits at most 2s for the writer to flush after the connection ends, then
  aborts it, so a handler that ignores cancellation cannot keep the process alive past its stop.
- Add `ModuleHandle::closed()`, a future that resolves once the module's connection has closed,
  so a module can end its own background work, and `ModuleHandle::is_closed()`.

## 0.19.4 — 2026-09-24

- `SpawnStreamError`'s three coded variants carry `body: Box<ErrorBody>` instead of an inline
  `ErrorBody`, so the error stays small when workspace features enlarge `ErrorBody`. Reading
  `body.code` or `body.detail` is unchanged. 0.19.3 was never published.

## 0.19.3 — 2026-09-24

- Add `SubcConsumer::spawn_subscribe`, the typed `supervisor.spawn_subscribe` call on channel 0:
  it takes an optional `SpawnCursor` and returns a `SpawnSubscription` whose `next()` yields each
  `SpawnEvent` until the stream ends. The daemon's two cursor refusals and the terminal it sends a
  subscriber that fell behind come back as `SpawnStreamError::CursorIncarnationMismatch`
  (`spawn_cursor_incarnation_mismatch`, with `current_daemon_incarnation`),
  `SpawnStreamError::CursorTooOld` (`spawn_cursor_too_old`, with `oldest_retained_cursor`) and
  `SpawnStreamError::SubscriberLagged` (`spawn_subscriber_lagged`, with
  `first_undelivered_cursor`), each after every event the daemon queued before it;
  `SpawnStreamError::code()` reads the code. The three codes are exported as constants, and
  `SpawnEvent` and `SpawnEventKind` are re-exported from `subc_client_rs::consumer`.
- Dropping or unsubscribing a channel-0 subscription now sends its Cancel frame, so the daemon
  releases the spawn subscriber. Before, a Cancel was sent only for a subscription on a route.

## 0.19.2 — 2026-09-24

- No library change. The real-daemon tests now start the daemon binary with
  `SUBC_CGROUP_PLACEMENT=disabled`, so they no longer leave cgroups under the caller's own.

## 0.19.1 — 2026-09-24

- Add `SubcConsumer::spawn_snapshot`, the typed `supervisor.spawn_snapshot` call: it returns the
  daemon's `SpawnSnapshot` (live processes with their spawn generations, and the cursor), and a
  daemon refusal as `CallError::Module` with its code. `SpawnSnapshot`, `LiveSpawn` and
  `SpawnCursor` are re-exported from `subc_client_rs::consumer`, so a caller needs no direct
  `subc-control` dependency.

## 0.18.7 — 2026-09-24

- Require subc-protocol 0.25.2. Since 0.18.5 this crate calls
  `error_codes::is_established_route_dead`, which first appears in 0.25.2, but it still accepted
  0.25.0, so a consumer locked at 0.25.0 or 0.25.1 got a compile error instead of an upgrade.

## 0.18.6 — 2026-09-24

- `open_route_with_admission_facts` (and its `_and_options` form) now keeps the daemon's refusal
  code and detail, like the plain route open: read them with `CallError::route_open_refusal()`.
  Before, a refused admitted open became an uncoded `NotSent`, so a caller could not tell
  `module_warming` (retry shortly) from `admission_facts_not_permitted` (configuration).

## 0.18.3 — 2026-09-23

- `PolicyResolver` releases a subject's state once its verdicts expire: expired
  cache entries are removed, and the subject's resolver route is closed and its
  `policy.subscribe` task aborted. Before, both grew with every subject seen.
- Add `PolicyResolver::footprint` and `PolicyResolverFootprint` (entries, held
  routes, running subscription tasks).

## 0.7.2 — 2026-08-24

- Add capability-addressed provider resolution from the catalog capabilities mirror.
- Add deterministic plural resolution, singular ambiguity/unprovided errors, and local identifier validation.
