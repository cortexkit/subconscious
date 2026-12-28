# Changelog

## 0.16.8

- No change in behaviour: its dependencies are newer.

## 0.16.7

- No change in behaviour: its dependencies are newer.

## 0.16.6

- No change in behaviour: its dependencies are newer.

## 0.16.5

- On Windows, a test's `nats-server` ends at once. The kit asked it to end, which Windows can't do, and then waited ten seconds before it ended it by force, in every test.

## 0.16.4

- No change in behaviour: its dependencies are newer.

## 0.16.1

- No change in behaviour: its dependencies are newer.

## 0.16.0

- Use the `subc-control` and `subc-client-rs` 0.52 release lines. Callers sharing subc types with these helpers need matching dependency versions.

## 0.15.0

- **Breaking for Rust crate users:** use the `subc-control` and `subc-client-rs` 0.51 lines. The control crate adds a field to `ConfigWatchEvent::Change`; callers sharing subc types with test helpers need matching dependency versions.

## 0.14.0

- Use the new client and control release lines that support confirmation before approving a request from another computer.

## 0.13.1

- Make the JWT expiry watch test verify that NATS removed the expired connection
  without relying on the socket close log.

## 0.13.0

- Update the test helpers to use the client, control, protocol, and transport
  release lines that support daemon safety levels.

## 0.12.0

- Build against subc-control and subc-client-rs 0.48.

## 0.11.0

- Require `subc-client-rs` 0.47.0 and `subc-transport` 0.19.0 to use the
  re-released connection SDK for `subc-protocol` 0.39.

## 0.10.0

- Update workspace dependencies for the new protocol and control wire releases.
  This takes subc-protocol, subc-control and subc-client-rs to incompatible
  releases, so the kit takes an incompatible bump too.

## 0.9.13

- Update workspace dependencies for the new protocol and control wire releases.

## 0.9.12

- Require subc-client-rs 0.45.0.

## 0.9.11

- Require subc-control 0.45.0 and subc-client-rs 0.44.5.

## 0.9.10

- Require subc-control 0.44.0 and subc-client-rs 0.44.4.

## 0.9.9

- Require subc-client-rs 0.44.0.

## 0.9.8

- Issue short-lived fixture user JWTs with `TrustChain::expiring_user_jwt`.
- Preloaded test accounts now carry JetStream limits so they can host KV buckets without ck-bus.
- Use UTC broker log timestamps so tests can compare them with JWT expiration times.
- Exercise register watch behavior on JWT expiry, with and without renewal, against real NATS.

## 0.9.7

- Windows: the PATH search for nats-server looks for `nats-server.exe`, so a rig finds an installed
  server without `CK_NATS_SERVER_BIN`.

## 0.9.6

- Require subc-client-rs 0.43.0.

## 0.9.5

- Raise the dependency floors for the accepting-drain release.

## 0.9.4

- Require subc-client-rs 0.41.2 and subc-control 0.42.0 for the settings release.

## 0.9.3

- Require Rust client 0.41.0 for the public registration-channel adoption API.
- Raise subc-control to 0.41 for scope lifecycle watches, with matching minimum dependency versions for the Rust SDK and sibling crates; no direct behavior changes.

## 0.9.2

- Raise the Rust client requirement to 0.40.2 for process-local module re-exports.

## 0.9.1

- Raise the Rust client requirement to 0.40.1 for additive module control hooks.

## 0.9.0

- Dependency-only breaking upgrade to client/control 0.40; public daemon control
  and signer APIs expose their types. Upgrade direct SDK dependencies together.

## 0.8.1

- Use implicit SDK identity in the supervised publisher example and connect its
  consumer after serving starts, so credential delivery and nonce signing also
  exercise registration-channel claims. Require client 0.39.1.

## 0.8.0

- Adopt client/control 0.39, protocol 0.37 and transport 0.18 types exposed
  by `PrivateDaemon` and the signer fixtures. This is a breaking Rust dependency
  upgrade; update direct dependencies used with those public APIs together.
  Route-close reasons are now non-exhaustive and include `AuthorityChanged`.
  The testkit does not enable configuration stamping.

## 0.7.0

- Adopt subc-client-rs 0.38.0 for scoped managed calls and watches. This is a breaking Rust dependency upgrade because the public API exposes SDK types; downstream users must upgrade their SDK dependency too. No wire behavior changes.

## 0.6.0

- Adopt control 0.38 and Rust client 0.37. `PrivateDaemon::control` and `HarnessSigner::answer` expose those dependencies' nominal types, so their upgrade requires a breaking Rust release. Test rig behavior is unchanged.

## 0.5.0

- Adopt the coordinated protocol 0.36 scope-type dependency family. **Rust migration:** add a wildcard arm to any `ScopeKind` match; `ScopeKind` is now non-exhaustive and includes `Federated`. Existing wire traffic to non-declaring providers is unchanged.

## 0.4.0

- Raise dependency floors for the resource-accounting wire release; the public dependency types require a breaking minor version.

## 0.3.1

- Adopt compatible dependency requirements for the updated route-open control types; no behavior change.

## 0.3.0

- Breaking: upgrade the protocol types exposed by signer manifests and observed principals to protocol 0.34, with Rust client 0.33 and transport 0.15. Example route opens no longer put a folder in the identity.

## 0.2.1

- Take subc-client-rs 0.32 with typed handler-panic failures, transport exit classification, IPv6 connections, bounded terminal replies and cooperative module stops. Public harness APIs are unchanged.

## 0.2.0

- Minor bump because this crate's public API carries subc-protocol types (`signer::HarnessSigner::observed_principals` returns subc-protocol `Principal`s), and subc-protocol moves to 0.33.0. Move to subc-protocol 0.33, subc-client-rs 0.31, subc-control 0.33 and subc-transport 0.14 together. No behavior change.

## 0.1.3

- `BusServer::start` no longer picks its client and monitoring ports itself.
  It used to bind a free port, release it and write the number into the
  nats-server config, so two brokers started at the same moment could be handed
  the same port; the loser exited with "address already in use" and its test
  timed out on `/healthz`. The config now asks nats-server to bind
  kernel-chosen ports (`listen`/`http` on `127.0.0.1:-1`) and to report them
  through `ports_file_dir` (both available in every supported nats-server,
  2.10 and later), and the kit reads `url` and `port` from that ports file.
  A server that never writes the file fails with a timeout naming the ports
  file and carrying the tail of the server's stderr and log; stderr now goes
  to `server.stderr` in the fixture directory. No API change.

## 0.1.2

- Move to subc-control 0.32 and subc-client-rs 0.30. No behavior change.

## 0.1.1

- The private daemon's config now has the central storage section every
  production config has: SQLite under the private data home. Each module's
  HELLO_ACK therefore carries a real per-module storage descriptor, so a module
  that opens its leased store runs under the kit. Before, modules got no
  descriptor and such a module degraded with "HELLO_ACK has no storage
  descriptor". No API change.

## 0.1.0

- Publish the private NATS bootstrap, config builder, throwaway signer and
  binary-backed private daemon rig for other module repositories.
- Require explicit test builds for ck-subc and ck-bus; stage all executables as
  content-addressed ckdev copies with cortexkit-test-support 0.1.9.
- Isolate child XDG homes, provision a machine id, bound startup waits, reap
  processes on Drop, and expose the connection file for consumer SDKs.
- Support optional missing-binary skips and strict CI prerequisites via
  CK_BUS_TESTKIT_REQUIRE=1.
