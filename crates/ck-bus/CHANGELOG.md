# Changelog

## 0.13.126

- Fonsos and Projects can also have the message hub start anew for a computer that was unpaired from all others.
- `ck health` and the doctor say "main computer" instead of "message hub". What a paired computer may do here is called "Use this computer as the main computer" instead of "Join this message hub".

## 0.13.125

- After a restore onto a single new computer, or after its undo, Fonsos and Projects can have the message hub start anew, with a new key and empty shared lists (`ckbus.hub_renew`). A hub that other computers use is left alone.
- Fonsos and Projects can ask which message hub this computer has chosen, also while that hub can't be reached. `ck hub join --cancel` needs it.

## 0.13.124

- Built with cortexkit-doctor 0.7.11.

## 0.13.123

- No change in behaviour: its tests use a newer `subc-core`.

## 0.13.122

- Tests only: they ask for the service version of this release.

## 0.13.121

- Tests only: on a Mac they take the helper programs that the run built beforehand.

## 0.13.120

- The memory module can ask the main computer to close the old shared-memory stream and open a mailbox and a file store. A hub keeps using the old stream until asked.
- Built with the newest `subc-control`.

## 0.13.119

- Automations (`basal`) may hear that the matches of a mail rule have changed, from Service Connections and from Browser and Computer Use. It gets no stored events with it.
- `ck-bus doctor check` reads the data folder if `cortexkit` is a link to another folder. Until now it ended without a report.

## 0.13.118

- No change in behaviour: its dependencies are newer.

## 0.13.116

- A computer whose join of another message hub came to nothing can go back to its own hub, with its id and its stored messages. If that hub is gone, no empty one takes its place. Connected Devices uses this from its next version on.

## 0.13.115

- A computer can become the message hub again after another one had the role. In all earlier versions its hub never started, because the bus did not know a folder that the message engine itself had made (`ocsp`).
- When the hub on this computer can't start, `ckbus.hub_status` and the health summary say why.
- `ck-bus --manifest | head -1` ends with one plain sentence instead of a crash report.

## 0.13.114

- No change in behaviour: its dependencies are newer.

## 0.13.113

- Asks for subc-daemon 0.82.0.

## 0.13.112

- Asks for subc-protocol 0.40.24.

## 0.13.111

- Its tests use the service library 0.81. The program itself is unchanged.

## 0.13.110

- **Access keys of modules that end are taken back at once again.** On a computer that belongs to no hub, the end of Approvals, Connected Devices or another module that can use a hub stopped the part of the message bus that does this, until the bus restarted. Its regular look for keys that nobody uses any more stopped with it.

## 0.13.109

- Refresh the service and client library requirements for the restore protocol changes. The program itself is unchanged.

## 0.13.108

- Takes subc-daemon 0.79 for its tests. The program is the same.

## 0.13.107

- Tests use the service library 0.78.0. Nothing else changed.

## 0.13.106

- On the message hub, a computer that is linked to yours can create, pause, end and confirm only its own readers. Until now it could name those of another computer in a few requests (`cortexkit-bus-naming` 0.5.37, with the message server's 0.1.11).
- Integration tests use the current service and daemon release requirements.
- Built with cortexkit-doctor 0.7.7.

## 0.13.105

- The hub remembers for good which chats were deleted, so that a computer that was off can't bring one back later (bucket `engram-deletions`, for Backup and Restore).
- A computer can no longer end the readers of another one on the hub.

## 0.13.104

- The Message Bus starts even if a different reader took the place of one it was rewinding. It keeps the reader and logs whether its start can skip part of the requested history.

## 0.13.103

- After a module's database is restored, the module can ask the Message Bus to send
  it the messages it missed, as far back as the bus still has them.
- After a home folder was put back from a backup, or while two computers used copies of one,
  the other computers took new messages from there for repeats and threw them away, for up to
  8 days or longer. Now the Message Bus counts its messages anew at every start. This helps as
  soon as the computer that sends has this version. Messages that already wait for another
  computer still arrive only once.
- When a message from another computer is dropped because it came before, the log says so with
  that computer's ID and the count (`repeats_dropped`), at most once a minute for each
  computer. Before, nothing showed it but a number in the metrics.
- On Windows, the message bus protects its threads from other programs of the same account,
  as the CortexKit service does.
- A message from another computer that expired before this one could read it stopped the
  clean-up of this computer's inbox on the hub for good. Now the clean-up goes on once the
  message is gone.
- A slow disk no longer holds up all messages between your computers while one of them is
  written down.
- After an older version of the service ran for a while, some entries of the activity history
  could be missing on the bus, because they have the same numbers as others. The recent ones are
  now sent, and a few entries can come twice. Ones far back in the history can still be missing
  there; `ck activity` shows them.
- When a module ended or its permissions changed, its sign-in could stay valid if the
  computer's clock had been ahead when the bus gave it out and was put right since: for as
  long as the clock had been ahead, and up to 15 minutes more. The bus now remembers the
  latest time of any sign-in it gave out and revokes all of them up to that time.

## 0.13.102

- The bus also starts when a later version of it has set a module's reader back, so
  `ck upgrade --undo` can bring this version back.

## 0.13.101

- While the Credential Vault is locked, the bus says that it waits for it, instead of "Not
  working" without a reason.

## 0.13.100

- Where Settings protection is on, the bus could count as a stranger to Connected Devices
  after a restart of the computer. It then didn't find the message hub ("hub_unavailable" in
  several modules) until it was restarted. Its first connection now waits until the module
  has registered.
- A computer that becomes the hub again starts as a new hub. Before, it came back with the
  key and the records of its earlier time. The modules took it for the hub they knew, and
  sharing between the computers could stay broken for good. Now the hub gets a new key, and
  every computer sends its records again. Messages that wait for a computer stay.
- This needs a Credential Vault with `bus-hub-tls-rotate/v1`. With an older one the hub comes
  back as before, and the log says so.
- While the hub gets its new key, `fed.hub_setup_error` in `ck health ckbus` says what it
  waits for, for example that the vault is locked.
- The hub's old records stay in `nats-hub/earlier` for 7 days and are then deleted.
- `hub.json` has the new member `role_generation`. An older ck-bus ignores it.

## 0.13.99

- When this computer can't reach your main computer, the Message Bus says so and why. For
  example: "Not connected to your main computer. This computer is signed out of CortexKit,
  so it only reaches computers on the same network. To sign in, run ck account login."
  `ck health ckbus` shows it. The bus itself still counts as healthy, because it works
  without the other computer. That you are signed out is only known with a version of
  Connected Devices that says so. With an older one, the sentence is that shared projects
  don't change here until the main computer can be reached again.
- For apps, `ckbus.hub_status` has the optional member `not_connected` with the reason,
  `signed_out` or `peer_away`. It is there only while a hub that was connected before can't
  be reached.
- After hours offline, sharing between your computers is back within seconds. ck-bus asks
  every five seconds whether Connected Devices has its connection to the hub computer
  again, and tries at least every 30 seconds after any other failure. A message that waited
  goes out as soon as the link is up. Before, the link could come back up to five minutes
  late, and the messages up to five minutes after that.
- Setting the clock, on this computer or on the hub's, no longer interrupts sharing. The
  sign-ins to the hub and to the message server are renewed by the time that has really
  passed, and a message that arrives twice is still recognised.
- Alfonso can show which quick session on OpenCode 2, Claude Code or Pi is working and when
  it was last used: Agent Coordination may read when a turn of Third-Party Harnesses starts
  and ends (`cortexkit-bus-naming` 0.5.33).
- A hub takes the records of a "Don't allow" that counts on all your computers, and of its
  end (`cortexkit-bus-naming` 0.5.32). The parts that write them come later.

## 0.13.98

- After most starts of the service the message bus is ready 10 seconds sooner. When the
  message server wasn't listening yet, ck-bus looked again only after 10 seconds. Now it
  looks again after a quarter of a second, and then more and more rarely, up to every 10
  seconds.
- While the message server is away, the log says so once at the start and then at most
  every 10 seconds, as before. The line `ckbus.bootstrap.down` has `next_attempt_ms`, the
  wait until the next attempt, in place of `period_ms`.

## 0.13.97

- When another program holds one of the message hub's two ports, the hub moves to two
  other ports by itself. Before, it stayed failed for good, for example when two people
  set CortexKit up on one computer at the same time. Only the ports change: the accounts,
  the certificate and the logins of the other computers stay. The hub moves at most once
  in 60 seconds.
- New op `ckbus.hub_port_taken`, with which the hub's server reports a taken port.

## 0.13.96

- Tested with `subc-daemon` 0.73.1.

## 0.13.95

- When this computer's hub becomes another one, the modules' credentials for the old hub
  end at once and their hub connections are closed, before the link goes to the new hub.
  Each module gets a new credential that names the new hub as soon as the link is up.
  Before, a module read the new hub for up to ten minutes and still believed it was the
  old one. A broken link that comes back to the same hub changes nothing, and neither do
  the credentials for this computer's own message bus.
- Settings protection can be turned on. This module has no settings, but refused every
  question about them, and the service took that for a refusal of the whole plan.

## 0.13.94

- Built with cortexkit-doctor 0.7.0. Nothing else changes.
- Windows shows this program as "Message Bus", with CortexKit's icon, in Task Manager and in firewall questions. It showed the file name.

## 0.13.91

- A module that asks for its credential while the service still finishes starting it waits up
  to three seconds instead of getting `ckbus_generation_not_live`. That answer is final, so
  the module stayed without the message bus until its next restart. It happened when a
  computer started everything at once.

## 0.13.90

- A connection that nobody uses any more stops reconnecting. async-nats goes on trying
  after every handle to a client is dropped, so the hand-off mover, or a start that failed
  halfway, could leave a client behind that presented a refused credential every four
  seconds until ck-bus ended. Connections in use still ride out every restart of the
  message server, with the same waits as before.

## 0.13.89

- No change in behaviour: its dependencies are newer.

## 0.13.88

- Built with subc-config 0.2.15. Nothing else changes.

## 0.13.87

- The manifest says that this module runs no code of others (`hosts_third_party_code: false`). A CortexKit release of it is now recognised as such, as the other modules are.

## 0.13.86

- Agent Coordination may read Service Connections' notice that a plugin's skills changed (cortexkit-bus-naming 0.5.31), so a Fonso learns about a new or changed skill without waiting for its next start.
- Built with subc-core 0.25.21 and subc-daemon 0.69.3 for its tests.

## 0.13.85

- Built with subc-os 0.1.83 and subc-control 0.52.12.
- Two people with their own accounts on one computer can both have a hub. The first account's hub has the usual ports (7422 and 17422), and the hub of every other account gets a pair of its own and keeps it, also when the first account is signed out. Your other computers learn the port from the hub. An existing hub keeps its ports.
- `ck-bus install-apply` without `--port` and `--monitor-port` keeps the ports that `server.conf` already has. Before, it wrote the default ports back.

## 0.13.84

- Files that wait on the hub for another computer are deleted by the hub's message bus, when the computer that sent or received them asks. Each computer writes only below its own id. This needs the Backup and Restore of the same release; an older one can't send files to a hub with this version.

## 0.13.83

- On Linux and macOS, everything the message bus creates in the data folder is closed to other accounts. On Ubuntu the group could read it, but only through a folder that was closed already.
- A test compares the documentation page with the settings schema. No runtime change.

## 0.13.82

- On a computer that uses only its own message bus, the message bus no longer asks the
  vault every 5 seconds for the key for sharing messages between computers (issue #180).
  The vault recorded every refusal, about 17,000 a day. After a refusal the message bus
  now waits longer each time, from 5 seconds up to 10 minutes, and asks again at once when
  the link to the hub changes or another request gets the key. A permission given later
  works within 10 minutes without a restart. Any other failure is still tried again after
  5 seconds.
- The other parts that share messages between computers wait the same way when the vault
  refuses one of their keys: setting up and running a hub, reading the leaf key, and
  signing and opening messages.
- Health says in plain words that sharing between computers isn't set up, instead of
  naming a stream that waits for a key.

## 0.13.81

- Server settings, operator tokens and the records that name accounts, users and issued grants are written through a new temporary file with a random name, readable only by you from the start. A file or link left at the old, guessable name is no longer used, and a failed write leaves nothing behind. On Linux and macOS the finished files are readable only by you too, unless an existing file's permissions are kept. Suggested in issue #177.

## 0.13.80

- After every start, a computer that is its own hub links to it within seconds. Until now
  the first attempt usually came a moment before the hub was up, and the next one a minute
  later, so for one to two minutes modules reported that the hub couldn't be reached. The
  log also names the real reason for that first attempt.

## 0.13.79

- The spending and media modules' existing consumers also receive the notice that a model
  list was withdrawn or is trusted again (cortexkit-bus-naming 0.5.29). Their delivery
  positions stay unchanged.

## 0.13.78

- A changed leaf permission reaches the live link to the hub. Until now a link kept the
  permissions it connected with, so after a hub upgrade another computer could miss a new
  permission, or keep a removed one, for up to 12 hours. The leaf now compares its grant
  with the hub's every 10 minutes and after each new hub connection, gets a new credential
  when they differ, and reconnects once. Nothing else on the local server reconnects.
- `ckbus.hub_status` answers a computer the hub issued a leaf credential to with
  `leaf_grant_digest`, the digest of the permissions it would be issued now. Leaves of an
  older hub, which does not send it, follow a changed grant at the 12-hour renewal as
  before.
- Renewing the leaf credential under the same permissions no longer reconnects the link.
  It reconnects once with the renewed credential, five minutes before the hub would close
  it for expiry.
- A peer leaf link is replaced through a new bridge, so the old link stays up until the
  bridge is open. Closing it first left the link down for 10 seconds or more.
- Record what the live leaf link was signed with in `leaf_connection.json`, so a restart
  before the reconnect still ends on the new permissions. On a computer that is its own
  hub, the first start of this version reconnects the link once, because no record exists.
- Health gains `fed.leaf_reconnect_pending`: why a live leaf link still has to be
  replaced, or null.

## 0.13.77

- `ck doctor` explains when a damaged account, access record, or sharing queue, or missing server files, prevents the Message Bus from working.
- Receive saved plugin access changes on the existing coordination consumer.
  Its live subscription and delivery position stay unchanged.
- ck-bus keeps running, with its NATS connections and every credential it issued, when
  the daemon is upgraded in place on macOS and Linux. It then opens its daemon
  connections, routes and watches again. Until the deadline the daemon announced has
  passed, a module missing from the new daemon's spawn snapshot keeps its credential,
  because the daemon may still be taking it over.
- A leftover request from a daemon connection that has ended can no longer be read as
  coming from the caller of a newer route.

## 0.13.76

- Agent Coordination and Magic Context can subscribe to live routing preference
  changes on this computer. The notification contains only a revision ID and
  grants no access to stored events or settings.

## 0.13.75

- The hub creates the `HUB_PLEXUS_EVENTS` stream and `plexus-watches` bucket on
  bring-online so Service Connections jobs can share events and watch cursors.
  The event stream deduplicates stable `Nats-Msg-Id` values for one day and
  discards the oldest events at its 1 GiB limit.

## 0.13.74

- Test only: the hand-off rig waits for each box server's leaf link before creating
  streams. Until then nats-server can hand a connecting client a half-built account
  whose JetStream setup still deletes the account's store directory, so a stream
  created meanwhile intermittently failed with "error creating store for stream" or
  lost its directory. The rig also checks that every stream it creates has a store
  directory.

## 0.13.73

- The hub admin and system connections (`ckbus-hub-admin`, `ckbus-hub-system`) no longer
  retry an expired credential forever. A timer releases each cached connection when it
  reaches its 10-minute reuse limit, so an idle connection closes before its 15-minute
  JWT expires. Until now the limit was checked only when the connection was asked for
  again, so an idle admin connection outlived its JWT, and the hub logged an
  `authentication error` every 4 s. These connections now try one reconnect after losing
  their link and then end; the next request opens a fresh connection with a fresh JWT.
- A connection that gives up reconnecting logs one WARN line,
  `ckbus.connection.gave_up`, naming the connection and the failed attempt's reason.
- FEDOUT provisioning's one-off connection ends after one failed reconnect too. Its
  key is forgotten right after use, so a client left reconnecting could never sign in
  again.
- `Broker::connect_box` takes a `Reconnect` mode. The bootstrap box connection and the
  hand-off mover keep reconnecting without limit.

## 0.13.72

- At boot, revoke a hub credential whose `hub.<module>` census row records a grant other
  than the module's current hub grant (`grant_changed`), or whose module has no hub grant
  any more (`grant_removed`), as boot already does for box credentials. Hub-module users
  belong to the federation account `fed_<machine id>`, so one update of that account's
  JWT retires them all and closes their live connections. The restarted ck-bus answers
  the old key with `ckbus_credential_superseded`, and the holder fetches a fresh
  credential with `ckbus.hub_credential`. Hub rows are skipped when boot knows no
  federation account, or the server holds no JWT for it.

## 0.13.71

- The hub creates the `vault-synced-items`, `fleet-records` and `fleet-record-results` buckets
  when it comes online, as it already did for the other hub buckets. Before this, the grants
  named these buckets but no computer created them, so vault secret sync and fleet records had
  nowhere to write.

## 0.13.70

- Use `cortexkit-bus-naming` 0.5.25. Placing this build grants the Credential Vault's
  `vault-synced-items` bucket, which turns on secret sync between computers that share a hub,
  and also brings the 0.5.24 grant-revoke rows.

## 0.13.69

- Test against `subc-core` 0.25.0.

## 0.13.68

- Test: the vault-recovery case no longer bounds how long the successful bootstrap
  attempt takes; the attempt numbers prove the recovery came on the first retry.

## 0.13.67

- Test against `subc-daemon` 0.68.1.

## 0.13.66

- Build tests against `subc-daemon` 0.68 and `subc-core` 0.24.155. No runtime change.

## 0.13.65

- Build against the client 0.52 release line and matching control and test dependencies.

## 0.13.64

- Tests build against subc-daemon 0.66.0. No runtime change.

## 0.13.63

- Build against the client 0.51 release line and matching control and test dependencies.

## 0.13.62

- Adopts cortexkit-bus-naming 0.5.23. Automations (`basal`) may read the `entorhinal.changes`
  bucket, so it can watch the `catalog.install` marker. From 0.5.22: the `fleet-records` and
  `fleet-record-results` hub buckets are provisioned (Connected Devices stays idle until the
  vault can sign fleet records); a module listed as an event kind's reader may fetch that event's
  body by id; routing's unused step live-hint grant is removed.

## 0.13.61

- Adopts cortexkit-bus-naming 0.5.21: the spending tracker's run ledger reader `m_astrocyte_runs`
  (Model Runner run start/end and Third-Party Harnesses turn start/end events) is planned and granted.

## 0.13.60

- Test dependencies move to subc-daemon 0.64.5 and subc-core 0.24.134.

## 0.13.59

- Provisions the per-computer spending totals hub bucket from cortexkit-bus-naming 0.5.20 and
  issues the spending tracker's hub credential. The core test dependency moves to 0.24.133.

## 0.13.58

- Update the daemon test dependency to 0.64.0 and the core test dependency to 0.24.130.

## 0.13.57

- Test against subc-daemon 0.63.0.

## 0.13.56

- Use cortexkit-bus-naming 0.5.19: `cerebellum` can read the `entorhinal` `changes` bucket
  (read only), so it learns when the computer's install set changes.

## 0.13.55

- Use cortexkit-bus-naming 0.5.18. Each grant holder (aft, broca, cerebellum, entorhinal, plexus)
  reads Cingulate's durable revoke stream with its own `m_{module}_revokes` consumer, and Cingulate
  becomes a bus participant that reads the holders' confirmations with `m_cingulate_revokes`.
  It also carries 0.5.17's `agent` memory kind: an agent's own memories on
  `ck.fleet.memory.agent.<durable agent id>` in the hub memory stream.

## 0.13.54

- Use the client release that supports confirmation before approving a request from another computer, and test against the matching daemon and testkit releases.

## 0.13.53

- Test against subc-daemon 0.61.0 and subc-core 0.24.125.

## 0.13.52

- Report whether the computer has never linked to a message hub in the live health probe, so unattended setup will not overwrite a previous hub choice.

## 0.13.51

- cortexkit-bus-naming 0.5.16: grant prefrontal the live
  `cerebellum.ability_access_changed.v1` hint, the notice that a person turned an
  ability on or off for one agent.

## 0.13.50

- Test against subc-daemon 0.60.0.

## 0.13.49

- On Windows, report an existing message hub store in Roaming instead of starting a fresh hub in Local. The module stays running to report the recovery command.
- After a message hub folder is moved, repair the paths in its generated `server.conf` without recreating the hub or changing its keys or data.

## 0.13.48

- cortexkit-bus-naming 0.5.15: the `m_prefrontal` durable also reads
  `event.basal.flow_copy_changed.v1`; its filter changes in place when this build starts.

## 0.13.47

- On Windows, store data under `%LOCALAPPDATA%\cortexkit`, like the daemon (cortexkit-store-types 0.2.3). Before this it went under `%APPDATA%` (Roaming), so files the daemon or setup pointed at in `AppData\Local` weren't there.

## 0.13.46

- Provision the `vault-recovery-key` hub bucket. Leaves and the vault module can
  read it and can write only the key for their own box ID. Grant prefrontal the
  live plugin-access-change hint.

## 0.13.45

- Use the control, client, and protocol versions that support daemon safety
  levels. Update the daemon and bus test fixtures to match.

## 0.13.44

- Run the supervised activity-reader test with its prebuilt fixture in CI, while retaining the local Cargo build fallback.

## 0.13.43

- Declare `message-bus/v1`, so other modules' settings can say they need the local message bus.



## 0.13.42

- Build against subc-control and subc-client-rs 0.48.

## 0.13.41

- A computer that has never linked to a hub reports `not_set_up`, not
  `unreachable`, while Connected Devices hasn't answered yet. During a first
  install Connected Devices may not even be installed, so `ckbus.hub_credential`
  refused with `unreachable` and the vault counted it as an outage for about a
  minute. After a first link, a silent Connected Devices still reads
  `unreachable`, and so does a computer whose link record can't be read.
## 0.13.40

- `ckbus.hub_identity_read` answers the retryable `not_ready` (with
  `retry_after_ms`) until ck-bus has applied its first hub view and, on the
  hub, read its record. It used to answer `{"hub": null}` in that window,
  which Connected Devices reads as a withdrawn pin.
- Calls to Connected Devices, including `leaf_bridge_open`, may take 45 s
  instead of 30 s, covering a bridge open's worst case.
## 0.13.39

- Build against subc-protocol 0.39.5, subc-client-rs 0.47.4 and subc-daemon 0.56.23.
- Build against subc-protocol 0.39.5, subc-client-rs 0.47.4 and subc-daemon 0.56.23.

## 0.13.38

- Report the hub as `not_set_up` until this computer first links to it, and
  remember that link across ck-bus restarts so later outages report `unreachable`.

## 0.13.37

- Declare `ck-bus` as the module's own name alongside `Message Bus`.

## 0.13.36

- Keep the NATS TLS client on ring when a workspace or release build also
  enables rustls's AWS-LC provider for `ck`.

## 0.13.35

- Declare the `network` icon for Message Bus.

## 0.13.34

- Declare the `Message Bus` display name in the ck-bus HELLO manifest.

## 0.13.33

- Use `subc-client-rs` 0.47.0 and update the test dependencies to the matching
  connection SDK releases.

## 0.13.32

- Test builds take cortexkit-bus-testkit 0.10.0.

## 0.13.31

- Test builds take subc-core 0.24.60.

## 0.13.30

- Update workspace dependencies for the new protocol and control wire releases.

## 0.13.29

- Update workspace dependencies for the new protocol and control wire releases.

## 0.13.28

- Require subc-client-rs 0.45.0.

## 0.13.27

- Test against subc-daemon 0.54.21.

## 0.13.26

- Require subc-client-rs 0.44.5 and use subc-control 0.45.0 in tests.

## 0.13.25

- The hub share's label for paired computers reads "Join this message hub".
  The apps now show it under a heading naming both computers, so the label
  no longer repeats "this computer". The share id and operations are unchanged.

## 0.13.24

- Use cortexkit-bus-naming 0.5.12. Event and live-hint filters, federation
  readers and publish grants no longer include the `prefrontal-core` alias,
  and that alias is no longer eligible for hub credentials.
- Startup no longer provisions the retired `m_thalamus` EVENT reader. It
  reports an existing durable as orphaned and leaves its cursor intact.
  Startup still provisions both `thalamus-harness` durables.

## 0.13.23

- Require subc-client-rs 0.44.4. Test against subc-control 0.44.0, subc-core
  0.24.25 and subc-daemon 0.54.12.

## 0.13.22

- Bundle SQLite 3.54.1 via rusqlite 0.43 to include the WAL-reset fix.
- Test against subc-core 0.24.23.

## 0.13.21

- Require subc-client-rs 0.44.2; test against subc-core 0.24.21.

## 0.13.20

- Hub credential issue and renew identify the pinned hub and the local hub-row
  generation. `ckbus.hub_status` reports the selected hub's link state to local
  direct and paired-computer callers.
- On a hub move, report `moving` until the new leaf links. Drain the old inbox for
  up to two minutes before re-pinning; the old hub serves for ten minutes after
  losing its role.
- Grant the hand-off mover exact Stream Info access to its own current-pin hub inbox
  so it can confirm that the old inbox is empty before re-pinning.
- Test against subc-daemon 0.54.10.
- Require subc-client-rs 0.44.1.

## 0.13.19

- Reach peer hubs only through Callosum's loopback bridge, without dialing advertised
  candidates. Open the bridge once the leaf has its credential, reopen it after a link
  outage, and back off after failed bridge opens. A self hub still uses its own listener.
- Test against subc-daemon 0.54.9.

## 0.13.18

- Require subc-client-rs 0.44.0, cortexkit-bus-testkit 0.9.9, and subc-core 0.24.19.

## 0.13.17

- Hub credential refusals distinguish a hub that is not set up from one that is unreachable.
  The `fed.hub_state` health metric reports the hub link without changing local-bus health.

## 0.13.16

- Takes cortexkit-bus-nats 0.5.10 (was 0.5.2).
- Test against cortexkit-bus-testkit 0.9.8.

## 0.13.15

- Test against subc-core 0.24.15.

## 0.13.14

- Test against subc-core 0.24.14.

## 0.13.13

- Print the ck-bus version with `--version` without starting the runtime.
- Test that a supervised ck-bus recovers when its first NATS connection fails.

## 0.13.12

- Test-only: require cortexkit-bus-testkit 0.9.7, whose Windows PATH search finds `nats-server.exe`.

## 0.13.11

- Use cortexkit-bus-naming 0.5.11: prefrontal's event durable also reads
  `event.basal.flow_version_changed.v1`. Startup changes the durable's filter in
  place.

## 0.13.10

- Require subc-daemon 0.54.4 for tests.

## 0.13.9

- Test only: the sentinel restart test waits for the verdict file instead of
  reading it the moment health answers up, since health reports the verdict
  from memory just before the file is written.

## 0.13.8

- Require subc-daemon 0.54.0 for narrow flow-scope authority.

## 0.13.7

- Provision prefrontal's delivery readers and session-liveness bucket at startup, even if prefrontal has not registered yet. Only `reserved:prefrontal` may manage agent durables. ck-bus no longer moves delivery resources between module ids.
- Require subc-daemon 0.53.3 for tests.

## 0.13.6

- Require subc-client-rs 0.43.0 and cortexkit-bus-testkit 0.9.6.

## 0.13.5

- Raise the dependency floors for the accepting-drain release.

## 0.13.4

- Require subc-daemon 0.52.0.

## 0.13.3

- Require subc-daemon 0.51.0.

## 0.13.2

- Declare that Message bus has no settings in the desktop Settings list.

## 0.13.1

- Require cortexkit-bus-naming 0.5.10. Reserve named census consumer creation for the bus credential while preserving participant KV watches.
- Apply consumer caps to new and existing module buckets, census, and hub streams. Leave box workload and hand-off streams uncapped.

## 0.13.0

- Require cortexkit-bus-naming 0.5.9. Name each hub inbox and its grant after the pinned hub key, and purge only that stream's confirmed deliveries. Preserve local deliveries across hub switches and drain an inbox under the previous key before retiring it on a self-hosted hub.

## 0.12.1

- Use cortexkit-bus-naming 0.5.8 to issue hub credentials to the vault and manifest reader, provision the two vault KV buckets in place, and include their scoped permissions in leaf JWTs.

## 0.12.0

- Add `ckbus.event_probe` to verify the latest stored event on an exact local subject without granting EVENT reads or returning the body.
- Compile the sentinel's timing overrides (the period and timeout of the round trip ck-bus
  publishes through the server to decide whether the bus is up) only when the `test-support`
  feature is enabled.

## 0.11.1

- Add and exercise a hub inbox purge fence based on confirmed acknowledgements and the current hub generation. Keep purging disabled in production until it can be coordinated with leaf remote changes; seven-day retention is unchanged there.

## 0.11.0

- Require subc-daemon 0.50.25 for tests.
- Require cortexkit-bus-naming 0.5.6 for the box mover's durable pull and acknowledgement permissions.
- Move hand-offs through FEDSEND, FEDOUT and the hub inbox. Sign with the vault and seal locally to the paired recipient; keep sequence numbers and retry bytes across restarts.
- Verify and deduplicate inbound frames by sender, epoch and sequence before delivering them through a box service import. Wait on transient vault and roster failures; quarantine malformed frames without retaining their ciphertext.
- Keep hub progress separate by recipient and inbound delivery separate by family. Report gaps, quarantine, dead letters and hub backpressure in health.

## 0.10.1

- Hold federation watches until a decision so ck-bus restarts leave the hub and its leaf links running.
- Recheck JWT renewal against the wall clock after sleep, and refuse to sign leaf connects with a JWT expiring within a minute.
- Revoke rotated leaf keys immediately and retain recent keys so removing a computer revokes them all.
- Skip damaged census rows at boot and replace them on issuance, revoking recoverable keys.
- Retry failed delivery-reader moves even when the module catalog has stopped changing.
- Drop stale connection targets when the system connection reaches a different NATS server.
- Reconcile hub stream limits in place, preserving stored messages and warning about immutable drift.

## 0.10.0

- Require cortexkit-bus-naming 0.5.4. Reconcile ROOM, WAKE and PEER in place with seven-day retention, discard-new, and exact inbound federation bindings. Provision the hand-off and shared hub streams and the federation-only readers.
- Apply box-account publish denies to every user. Revoke changed logins at boot so clients fetch the new permissions, including cerebellum's raw run-event subscriptions.
- Issue and renew scoped hub credentials for eligible modules over the existing local server, with separate census entries and access limited to each module's hub streams.
- Move the delivery readers and session-liveness bucket to the sole registered prefrontal authority, in either direction, without blocking bus startup. Preserve work-queue messages and resume ROOM after the old acknowledgement floor.
- Restrict each federation-only WAKE and PEER reader to its named authority. Keep those readers out of the agent-durable list.

## 0.9.1

- `fed.remote_state` reports `connected_via_bridge` only when the live leaf link's peer is
  the relay bridge's port. An open bridge alone no longer marks a direct link as bridged.

## 0.9.0

- Require cortexkit-bus-naming 0.5.0: prefrontal owns the delivery and EVENT
  readers and session-liveness bucket. Keep accepting both attested authority ids
  for rollback, and keep other modules' filters on both publisher names.
- Move empty `m_prefrontal-core` delivery readers to `m_prefrontal` on INBOX,
  CORE_WORK and ROOM. Refuse startup with the stream and pending/ack-pending
  counts in health if any old reader still has work; leave its cursor intact.
- After all delivery readers are provisioned, delete the retired
  `prefrontal-core.session-liveness` bucket. A refused move leaves the old bucket
  and its entries untouched. Keep the old EVENT durable for later retirement.
- Refresh the permission and provisioning goldens from naming 0.5.0; resolve
  cortexkit-bus-nats 0.5.2 and cortexkit-bus-inmemory 0.4.1 for its naming support.

## 0.8.1

- Require cortexkit-bus-naming 0.4.8 so event and live readers accept both
  `prefrontal-core` and `prefrontal` publisher subjects before the module rename.
- Accept either daemon-attested reserved id for delivery authority and agent-durable
  operations. Keep all existing durables, streams, buckets and subjects; only the
  authority's own event and live publish prefixes follow its attested id.

## 0.8.0

- Require cortexkit-bus-naming 0.4.7; use the `aft`-specific send-state filter
  and remove the `astrocyte` payer-row reader from the permission fixtures.
- Require cortexkit-bus-naming 0.4.6, whose HUB_IDLOG refuses an append when
  storage is full instead of dropping its oldest entry.

- Add this machine's side of the leaf link to the user's hub. `ckbus.leaf_watch`
  (a watch) sends the local server's wrapper `{generation, remotes}` on open and
  after each change, and `ckbus.leaf_sign` signs the hub's 15-character connect
  nonce with the vault's `signing:bus-leaf:1`, answering `{jwt, signature_b64}`.
  Both are admitted only to `reserved:nats-server`.
- Follow callosum's hub row (`callosum.hub_watch`, with `callosum.hub_read` every
  60 s while the watch is down). Exactly one hub is allowed. A peer hub is dialled
  at its candidate addresses with its SPKI pin, falling back to a relay bridge from
  `callosum.leaf_bridge_open` after a failed round. A self hub waits for the local
  hub, and the hosted hub is not dialled yet.
- Get the leaf JWT from the hub computer (`ckbus.hub_leaf_issue` on
  `fed:<fingerprint>:ckbus`), retrying from 1 s up to 5 min. Renew it at half its
  life and bounce the leaf connection once at a quiet moment (within 1 h), and
  request a new one when the leaf key changes.
- Create the federation account `fed_<machine id>` (recorded in
  `fed_account.json`, JetStream enabled, no streams or signing key yet) once a hub
  is named. The leaf remote binds only that account and denies `fedlocal.>` and
  `fedout.>` both ways.
- The system user may read the server's `LEAFZ` report (from cortexkit-bus-naming
  0.4.5's system grant, which ck-bus now pins), so the link's state and
  connection id are known. Health gains `fed.hub_kind`, `fed.remote_state` and
  `fed.jwt_expires_at_ms`; every existing health field is unchanged.
- Add the hub computer's side. When callosum's hub row names this computer
  (`source: "self"`), and again only after a hub key rotates, hub setup signs the
  hub operator, its system account and the user's hub account with the vault's
  `signing:bus-hub-operator:1`, issues the listener certificate for
  `signing:bus-hub-tls:1` (kept in `hub.json`, so restarts serve the same bytes),
  and writes `<cortexkit data dir>/nats-hub/server.conf` (full resolver, JetStream
  domain `hub`, `leafnodes { no_advertise: true }`, one loopback admin listener on
  17422). Once the hub instance answers, it pushes the hub account and creates
  `HUB_IDLOG`, `KV_residence` and `OBJ_cuts`.
- `ckbus.hub_server_watch` (a watch, `reserved:nats-hub`) sends `{generation}`, plus
  `hub_listener: {port: 7422, cert_der_b64}` once setup has written the
  configuration; the listener is withdrawn when this computer stops being the hub.
  `ckbus.hub_tls_sign` (`reserved:nats-hub`) signs TLS 1.3 server
  `CertificateVerify` content with the hub TLS key, at most 20 a second with a
  burst of 40. `ckbus.hub_identity_read` (`reserved:callosum`) answers
  `{spki_sha256, leaf_port}`, or `{hub: null}` on a computer that is not the hub.
- `ckbus.hub_leaf_issue` answers only callosum's forward from a live paired
  computer (harness `fed-computer:<fingerprint>`). It takes that computer's
  machine id from `callosum.peer_keys_read`, signs a 24 h leaf JWT with
  `signing:bus-hub-account:1` carrying that box's leaf grant, creates its
  `HUB_INBOX_{box}`, and records the issue under the fingerprint. The hub
  computer's own leaf gets its credential the same way, locally.
- Follow `callosum.paired_devices_watch`. A computer named by a tombstone or gone
  from the list has its leaf key revoked in the hub account, which the hub server
  applies by closing that leaf connection; a later issue for it is refused.
- Declare the `peer-sharing/v1` share `hub`, holding only `ckbus.hub_leaf_issue`,
  for computers. Health gains `fed.hub_setup`, `fed.hub_setup_error`,
  `fed.hub_leafs_connected` and `fed.hub_issued`.

## 0.7.4

- Require subc-client-rs 0.41.2, subc-control 0.42.0, subc-daemon 0.50.0 and cortexkit-bus-testkit 0.9.4 for the settings release.

## 0.7.3

- Adopt cortexkit-bus-naming 0.4.4: the `astrocyte.multiplier` bucket takes
  values up to 64 KiB (8 MiB in total), up from 8 KiB, so per-plan multiplier
  entries of 14 to 16 KiB fit. An existing bucket's limits are raised in place
  at boot; its keys and history stay.

## 0.7.2

- Record a digest of each issued module grant in the census (ck-bus's bucket
  of issued bus credentials). On restart, revoke only credentials whose
  permissions changed or were removed, including older entries without a
  digest, in one batched account update before readiness. Unchanged
  grants keep their connections; credential retirement leaves durable cursors
  and stored data intact.

## 0.7.1

- Adopt cortexkit-bus-naming 0.4.3: the retired `prefrontal-routing` id gets no permissions or durables, and Cerebellum's display event filter follows tool-display's `display_record_ready` name.

## 0.7.0

- Adopt cortexkit-bus-naming 0.4.2, cortexkit-bus-nats 0.5.0 and
  cortexkit-bus-inmemory 0.4.0. Provision the seven declared module KV buckets,
  reconciling their limits in place without recreating stored keys. Refuse
  incompatible immutable backing-stream settings with a named error.
- Bound each module bucket's watch consumers to eight times its owner-and-reader
  count. Reconcile an existing cap in place, as supported by NATS 2.15.0, without
  recreating the stream or keys. Return durable-plan rows and the orphan count as
  a typed result on the boot path.
- Grant module bucket writes only to their owner and bucket-scoped read/watch
  APIs only to owners and declared readers; keep census isolation unchanged.
  Refresh the local permission golden for these grants and the expanded event
  consumer table, including multiple owner-namespaced durables per module.
- Include naming 0.4.2's additional event readers and view buckets, including
  astrocyte attribution facts, and regenerate permission and provisioning fixtures.
- Report retired module durables as orphaned in the bootstrap plan log and health
  detail without deleting their cursors. Keep `m_prefrontal-routing`, which is
  still declared by naming. Correct the documented message-plane count to nine.

## 0.6.12

- Require Rust client 0.41.0 for the public registration-channel adoption API.
- Raise the daemon requirement to 0.49.0 for opt-in phone build facts on route
  binds, and align the co-bumped protocol and Rust client requirements.
- Raise subc-control to 0.41 and subc-daemon to 0.49 for scope lifecycle watches, with matching minimum dependency versions for the Rust SDK and sibling crates; no direct behavior changes.

## 0.6.11

- Raise the test-only subc-daemon requirement to 0.48.0 for typed script entries.

## 0.6.10

- Raise the Rust client requirement to 0.40.2 and testkit to 0.9.2 for process-local
  module re-exports.

## 0.6.9

- Raise the Rust client requirement to 0.40.1 and testkit to 0.9.1 for additive
  module control hooks.

## 0.6.8

- Raise daemon and control test dependencies for script-aware module launches.

## 0.6.7

- Dependency-only upgrade to client/control 0.40, daemon 0.46 and testkit 0.9;
  the binary uses these types internally and bus behavior is unchanged.

## 0.6.6

- Let the SDK attest supervised vault calls implicitly, using a connection
  claim or the legacy launch nonce instead of a conflicting explicit identity.
  This restores bootstrap when the configuration gate is not stamped but the
  module uses the private registration channel.
- Require client 0.39.1 for launch-nonce provenance diagnostics and daemon
  0.45.1 for the native Windows admission fixtures.

## 0.6.5

- Raise SDK and test-helper requirements to client/control 0.39, protocol
  0.37, transport 0.18, daemon 0.45 and bus-testkit 0.8. This binary-only
  dependency update keeps bus behavior unchanged and does not enable stamping.

## 0.6.4

- The routing module's new id, `striatum`, gets the same bus access as `prefrontal-routing`, from the shared bus naming tables (cortexkit-bus-naming 0.3.4) that define each module's event durable and live-hint reads: its own event durable `m_striatum` reading Insula's quota events, the runners' content-free `step.finished.v1` live hints, and the standard participant grants for its own id. Bootstrap creates `m_striatum` beside `m_prefrontal-routing`, which is unchanged. The new id stays reserved and disabled in the daemon until the routing module moves.

## 0.6.3

- `m_prefrontal-core` also reads Basal's fifth flow-instance lifecycle event, `event.basal.flow_instance_rescheduled.v1` (cortexkit-bus-naming 0.3.3). Bootstrap adds the subject to the existing durable's filter in place and keeps its position in the stream. Basal already publishes under `event.basal.>`; core's delivery-authority grant gains the matching content-free hint subject, `live.basal.flow_instance_rescheduled.v1`, as for the other four.

## 0.6.2

- Require subc-client-rs 0.38.0 for scoped managed calls and watches. This dependency-only patch keeps wire behavior unchanged.

## 0.6.1

- Refresh daemon/control and Rust-client requirements for the extensible supervisor resource API. This dependency-only release keeps bus wire behavior unchanged.

## 0.6.0

- Adopt the coordinated protocol 0.36 scope-type dependency family. **Rust migration:** add a wildcard arm to any `ScopeKind` match; `ScopeKind` is now non-exhaustive and includes `Federated`. Existing wire traffic to non-declaring providers is unchanged.

## 0.5.6

- Raise dependency floors for the resource-accounting wire release.

## 0.5.5

- Adopt cortexkit-bus-naming 0.3.2, replacing the routing change in 0.5.4,
  which was never placed (deployed). `prefrontal-routing`'s durable returns to Insula quota
  events only; its exact runner step hints are plain live subscriptions, with no
  additional JetStream rights. Bootstrap updates existing durable filters in
  place, preserving their delivered positions.
- Derive live subscriptions from both code-reviewed reader allowlists and refresh the
  permission goldens. The removed `thalamus-pi` runner no longer contributes any
  reader or permission rows; existing orphaned durables are not deleted.

## 0.5.4

- Adopt cortexkit-bus-naming 0.3.1 so `prefrontal-routing` can read the exact
  `broca.step.finished.v1` and `thalamus-harness.step.finished.v1` events and live
  hints for per-model speed statistics. Bootstrap updates its existing event
  durable's filters in place, preserving its delivered position; other live
  subjects remain refused.

## 0.5.3

- Test only: the revocation tests' severed-socket check waits for the client's
  `disconnected` event instead of polling its connection state. A kicked client
  whose credential is still valid reconnects at once, so the state poll could
  miss the disconnect and fail at random. No change to the binary.

## 0.5.2

- Move the subc-daemon dev-dependency requirement to 0.40.0; no behavior change for the binary.

## 0.5.1

- Adopt compatible dependency requirements for the updated route-open control types; no behavior change.

## 0.5.0

- Adopt cortexkit-bus-naming 0.3.0, bus-trait 0.3.1, bus-nats 0.4.0 and
  bus-inmemory 0.3.2. Bootstrap creates INBOX, CORE_WORK and DELIVERY_DEAD and
  the durables specified by bus-naming, including `m_prefrontal-core` on the two command
  streams and `c_ckbus_dead` on both dead-letter streams.
- Extend the existing stream-limit reconciliation path: EFFECT loses its 24-hour
  age eviction and gains a 16 KiB message cap through an in-place update that
  preserves messages and stream identity. Both dead-letter streams explicitly
  use a 120-second duplicate window. Unset message caps and duplicate windows
  are omitted from the wire configuration, not sent as zero.
- Refresh the vendored permission golden and provenance from bus-naming 0.3.0:
  only new delivery publish, durable and refusal rows. The live-only golden stays
  unchanged because these streams do not carry events or live hints. The minor
  bump marks the new reliable-delivery provisioning contract
  and adoption of the breaking shared naming API.

## 0.4.22

- Complete revocations whose recorded kick targets belong to an old server
  instance instead of retrying them forever on a missing responder. Compare targets
  with the connected system server's ID and log skipped targets; unknown server IDs
  and other kick failures still defer.

## 0.4.21

- Take cortexkit-bus-naming 0.2.10: bootstrap provisions `m_cerebellum`, an
  event reader on the runners' exact `turn_started.v1` and `turn_ended.v1`
  subjects from `thalamus-harness` and `thalamus-pi`. The browser module's
  credential can pull that durable and subscribe to the same four subjects as
  live hints. No existing durable's filters change.

## 0.4.20

- Take cortexkit-bus-naming 0.2.9: bootstrap provisions the Pi runner's event
  reader, `m_thalamus-pi`, on the compaction provider's `compaction.>` events,
  adds the Pi runner's `compaction.>` events to `m_magic-context`'s filters and
  its `step.finished.v1` subject to `m_astrocyte`'s. Existing durables keep
  their cursors when their filters change.

## 0.4.19

- Declare `bind-no-project/v1`. ck-bus never reads a project from a route's bind,
  so the daemon now sends it none instead of filling the `/` placeholder.

## 0.4.18

- Upgrade to protocol 0.34 and Rust client 0.33. Credential routes use project-free identities instead of attributing the connection-file directory as a project.

## 0.4.17

- Test-only: prove that health answers while a broker call is still pending,
  rather than asserting a 500 ms ceiling on health-response latency.
- Test-only: give the reply-permission probe's healthy control its own round
  budget, independent of the production probe's short failure-detection round.
- Health summaries use plain sentences instead of untranslated detail keys.

## 0.4.16

- Test-only: the activity-identity test's relay treats a reset or broken
  pipe from the exiting supervised reader as the end of the connection, as
  it already treated EOF. On Linux the reader's socket can close with unread
  bytes and reset, which panicked the relay and failed the test. No module
  change.

## 0.4.15

- Builds against subc-daemon 0.38.0. No change to the module itself.

## 0.4.14

- Take `cortexkit-bus-naming` 0.2.8, whose reader table gives `astrocyte` the
  runners' `step.finished.v1` events. Live subscriptions mirror the event
  reader's filters, so Astrocyte may now subscribe to
  `ck.{acct}.live.{broca,thalamus-harness,thalamus}.step.finished.v1`; before,
  those subscriptions were refused.

## 0.4.13

- Live subjects, `ck.{acct}.live.<module>.<kind>`: plain publishes, delivered only to
  current subscribers and captured by no stream. A credential publishes live only on
  its own module's subjects, and its live subscriptions mirror its event durable's
  filters exactly, so the live root never widens what a module can observe.

## 0.4.12

- Take subc-client-rs 0.32: a module handler panic now fails serving instead of being silently ignored. After the module handshake completes, daemon disconnects remain clean exits on every OS, with EOF/reset reported through the connection-end hook; handshake disconnects remain errors.

## 0.4.11

- Takes subc-protocol 0.33 and the matching SDK, daemon, control, transport and bus-testkit releases (`ToolCallRequest` gains the optional `output_refs` member). No behavior change.

## 0.4.10

- Test-only: initialize the new optional scope folder/project activity fields in mirror fixtures. Runtime behavior is unchanged.

## 0.4.9

- Test-only: make the activity mirror backoff test independent of real time before Tokio time is paused, and verify the configured retry delay.

## 0.4.8

- Fixed: the daemon's activity ledger never reached the bus. The bus module's grant did not allow publishing `ck.{acct}.event.subc.activity.v1`, so the server refused every copy and the mirror retried every 15 s without storing anything. The grant (from `cortexkit-bus-naming` 0.2.7) now allows exactly that subject, and a live-server test checks that the copy is stored and that publishing another module's events is still refused.
- `m_prefrontal-core` also reads Basal's four flow-instance lifecycle events (`event.basal.flow_instance_created.v1`, `_extended`, `_ended`, `_expired`). Bootstrap widens the existing durable in place and keeps its position on Broca's events.

## 0.4.7

- Create the `m_thalamus` durable reader so the Claude Code gateway can read Magic Context's compaction notices, and widen `m_magic-context`'s filter to also read `event.thalamus.compaction.>`. Bootstrap's create-or-update widens the existing durable in place, so Magic Context keeps its reading position. Takes `cortexkit-bus-naming` 0.2.6.

## 0.4.6

- Create durable readers for compaction events before modules connect:
  `m_magic-context` reads thalamus-harness and broca compaction events, while
  `m_thalamus-harness` and `m_broca` each read magic-context compaction events.
- Use the commons-maintained tryhard 0.5.2 copy, which omits Tokio's test clock
  from normal dependencies so production bus binaries do not link test-only time.

## 0.4.5

- Take cortexkit-bus-naming 0.2.4, whose event-consumer table adds
  `prefrontal-routing` reading insula events: bootstrap creates its durable
  `m_prefrontal-routing` and issues its own-durable pull, ack and info grant.

## 0.4.4

- Take cortexkit-bus-naming 0.2.3: bootstrap the closed event-consumer table's
  `m_prefrontal-core` (broca events) and `m_astrocyte` (insula events), and issue
  their own-durable pull, ack and info grants. Event names support 1–4 tokens.
- Reconcile module consumers in place, retaining acknowledgement floors and
  refusing immutable configuration changes without deleting a durable.
- Raise existing event streams' per-subject cap from 10,000 to 100,000 in place,
  preserving stored messages and logging the old and new limits.
- Take `cortexkit-bus-trait`, `cortexkit-bus-inmemory` and `cortexkit-bus-nats` 0.3.0 from crates.io instead of a commons git revision, so the build carries one copy of `cortexkit-bus-naming` (0.2.3) rather than also its 0.2.1 through the git-pinned crates.

## 0.4.3

- Move to subc-control 0.32 and subc-client-rs 0.30. No behavior change.

## 0.4.2

- Reuse cortexkit-bus-testkit for acceptance tests' NATS bootstrap, signing
  fixtures, ckbus configuration and machine ids instead of maintaining a private
  broker rig. Existing acceptance daemons remain in-process.

## 0.4.1

- Basal (the flow engine) may publish its own module events on
  `ck.{acct}.event.basal.>`, as every other participant may on its own. Its
  first lifecycle event was refused as a permissions violation, and the server
  closed the connection its event reader shares, so the reader delivered nothing.
  It still cannot publish another module's events.
- Take the commons bus crates at 0.3.0 (bus-naming 0.2.1). Publishes now return a
  receipt that reports a deduplicated publish; bus behavior is otherwise unchanged.

## 0.4.0

- Upgrade the Rust SDK and protocol dependencies for non-exhaustive scope selectors and per-scope bind proofs. Bus behavior is unchanged.

## 0.3.18

- Raise the daemon test dependency to `subc-daemon` 0.35, whose public config types gained the `privileged_operator_prompt` setting. Bus behaviour is unchanged.

## 0.3.17

- Reinstate the activity-ledger mirror on `ck.<account>.event.subc.activity.v1`, preserving each entry's `(daemon_incarnation, seq)`. Advance `activity_cursor.json` only after broker storage acknowledgement, and back off and resume from it on failure or restart.
- Start fresh or damaged cursors at query head without backfill. When the daemon refuses a saved cursor or ends a feed that fell behind, replay the entries it still keeps in its ledger file, in sequence order, then follow from its current head. Entries the daemon already deleted under its 30-day or size limit can't be replayed; the mirror logs each such gap with its first and last sequence numbers.
- Share the vault's supervised launch-identity helper with the mirror preflight. SDK activity reads carry `reserved:ckbus`; missing identity warns once about unverified local reads, and nonce-read errors stop initialization.
- Test-only: tests wait for the mirror's checkpoint signal instead of reopening the cursor file, which on Windows made the checkpoint's file replacement fail.
- Scope test mutex guards before asynchronous waits so all-targets strict clippy accepts the mirror tests.

## 0.3.16

- Withdraws 0.3.15, which never shipped: the activity ledger's bus copy returns in a later release, once it passes on Windows. The code is identical to 0.3.14.

## 0.3.14

- Test-only: use paused Tokio time to check that health checks respond while a probe is hung, without measuring elapsed wall-clock time.

## 0.3.13

- Update the internal bus module to `subc-protocol` 0.31 and `subc-client-rs` 0.28, with control, transport and daemon test dependencies upgraded together. Bus consumers need no request changes; this dependency update does not declare `call-modes/v1` or implement provider mode handling.

## 0.3.12

- Expect the shared accessor's named-pipe nonce source in supervised Windows provenance tests; Unix still expects the descriptor source.

## 0.3.11

- Use `cortexkit-lease` for durable replacement of state and install files.

## 0.3.10

- Moves to `subc-protocol` 0.30 and `subc-client-rs` 0.27. No behaviour change.

## 0.3.9

- Test-only: the tests' helpers (temporary directories, process-liveness checks, and copies of test programs under `ckdev-` names) now come from the published `cortexkit-test-support` crate, which other CortexKit repositories also use, instead of a private copy in this repository. No runtime change.

## 0.3.8

- Build time only: the build script watches the workspace `Cargo.lock` only when it exists. Built from a registry or vendored copy there is no workspace lock two levels up, and cargo treats a missing watched path as always changed, so every consumer rebuilt this crate on every build.

## 0.3.7

- Build time only, no runtime change: the build script, which stamps the git commit into the binary, no longer recompiles the crate on every cargo run in a git worktree. It watched `.git/HEAD` and `.git/refs` paths that don't exist when `.git` is a worktree's file, and cargo treats a missing watched path as always changed. It now resolves paths with `git rev-parse --git-path` and watches only the existing HEAD, current branch ref, `packed-refs` and index, so a rebuild happens only when the checked-out commit or the index changes.

## 0.3.6

- `install-apply --conf-only` takes two new flags, which `ck setup` uses to upgrade an existing install. `--keep-existing` keeps a monitoring listener that is already on another port: it reports `"status": "kept"` and a `health_url` for that port instead of refusing, and it cannot be combined with `--monitor-port`. `--dry-run` writes nothing and reports `"would apply"` where a write would happen. Without these flags, behaviour is unchanged. A non-loopback listener is still refused under every flag.

## 0.3.5

- Update the test daemon dependency to subc-daemon 0.32 whose macOS launches give each supervised module its own privacy identity.

## 0.3.4

- `install-apply` enables loopback-only NATS HTTP monitoring (`--monitor-port`, default 18222), refuses a collision with the client port, and reports the plain `/healthz` URL for daemon health probes. `--conf-only` upgrades the monitoring line in an existing rendered `server.conf` without rewriting JWTs, keys or resolver data, preserving its mode and leaving identical configurations untouched.

## 0.3.3

- Updates the SDK, daemon and wire dependency cascade for subc-protocol 0.29.0 (`ToolCallRequest.preset` and `ScopeAttributes.flow_id`), a release breaking for Rust struct literals. No other behavior change.

## 0.3.2

- A credential census read interrupted by a reconnect of ck-bus's own bus connection is replayed instead of timing out, within the same five-second budget. A census that cannot be read for any other reason (its stream is missing, or the broker returns an error or no reply in time) still makes the issuance fail with `ckbus_census_unavailable`; it is never treated as an absent entry.

## 0.3.0 — 2026-10-02

- Update Rust client and control dependencies to 0.25 and 0.27 for per-route close reasons and channel-addressed lifecycle pushes.

## 0.2.1 — 2026-10-01

- Takes `subc-protocol` 0.28.0, whose `ToolCallRequest` gains an `origin` field (see that crate's changelog), and the matching minor releases of the crates built on it: `subc-client-rs` 0.24, `subc-control` 0.26, `subc-transport` 0.9 and `subc-daemon` 0.27. No other change (a test sets the new `role_versions` route.open field to `None`).
