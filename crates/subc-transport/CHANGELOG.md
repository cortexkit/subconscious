# Changelog

## 0.20.8

- On Windows Server over Remote Desktop, `discover` finds the running service, too. Such a session has a temporary folder of its own, and the service has its file in the one above.

## 0.20.7

- No change in behaviour: its dependencies are newer.

## 0.20.6

- Check the connection-file candidate order against the same examples as the TypeScript client. Discovery behavior is unchanged.

## 0.20.5

- `connect_local` connects to the service's local endpoint on every system. On Windows it waits up to five seconds while the service's pipe is busy, which happens when two programs connect at the same moment.

## 0.20.4

- Discovery skips a refused endpoint from the caller's `XDG_DATA_HOME` when the installed service has a readable connection file. A service definition's data home still takes precedence over the usual `~/.local/share` location, and a named connection file never falls back.
- `discover` and `discover_reachable` find a service that keeps its data in another folder: below `XDG_DATA_HOME`, and without that variable where the definition of the installed service says. `connection_file::run_dir` says for the service and for every reader where the file lies.
- Add `ServiceHomes`: the data folder and the settings folder that the definition of the installed service names, for a program whose environment doesn't have them.
- `ServiceHomes` finds the folders in a systemd unit with spaces around the equals sign of `Environment`.
- Add `ServiceHomes::read_definition`, which tells a folder that can't be read from one that isn't named, and `ServiceHomes::installed_definition`, the text of the installed definition.
- `ServiceHomes` reads a service definition as launchd and systemd do. It took a folder from a line that somebody had commented out, and in a systemd unit from the first of two `Environment=` lines for the same variable, although the last one counts. Where it isn't certain which folder the service uses, `read_definition` gives an error.

## 0.20.2

- No change in behaviour: its dependencies are newer.

## 0.20.1

- On Linux, `discover` also looks in `/run/user/<uid>` when `XDG_RUNTIME_DIR` isn't set and `HOME` is the account's own home folder. After `su - ada` or `sudo -u ada`, `ck` and modules' commands find that user's running service without further help.

## 0.20.0

- Use the `subc-protocol` 0.40 release line for the frames passed by transport.

## 0.19.1

- Tests: Require short-key errors at both handshake peers and a fresh client nonce for each handshake.

## 0.19.0

- Re-release the code from 0.18.6 under a new minor version. Patch releases
  0.18.5 and 0.18.6 moved `subc-protocol` across minor versions and are yanked.
  Use `subc-transport` 0.18.4 with `subc-protocol` 0.37, or `subc-transport`
  0.19 with `subc-protocol` 0.39.

## 0.18.6

- Update workspace dependencies for the new protocol and control wire releases.

## 0.18.5

- Update workspace dependencies for the new protocol and control wire releases.

## 0.18.4

- Keep a readable installed daemon run-dir connection file ahead of temporary
  credentials even if the daemon is not yet listening.

## 0.18.3

- Test only: the stale-file discovery test decides reachability by port, so a
  freed port taken by another process can no longer fail it.

## 0.18.2

- Add `connection_file::discover_reachable` and `ReachableDiscovery` so implicit
  discovery can skip stale endpoints and report the skipped files and remaining
  candidates. An explicit path or `SUBC_CONNECTION_FILE` is still exclusive,
  and `discover` is unchanged. Non-blocking opens refuse non-regular connection
  files without hanging. Requires subc-os 0.1.50 on Windows and rustix's `fs`
  feature on Unix.
- Detect refused loopback connections during default discovery on Windows
  without waiting for SYN retries. Other connection errors stay inconclusive.

## 0.18.0

- Adopt protocol 0.37 types in public frame I/O and raise the OS helper floor
  to 0.1.35. This is a breaking Rust dependency upgrade: downstream code
  exchanging protocol frames or errors must upgrade its protocol dependency
  too. `RouteCloseReason` now includes `AuthorityChanged` and is
  non-exhaustive; include a wildcard arm in matches. Transport wire framing is
  unchanged.

## 0.17.0

- Adopt the coordinated protocol 0.36 scope-type dependency family. **Rust migration:** add a wildcard arm to any `ScopeKind` match; `ScopeKind` is now non-exhaustive and includes `Federated`. Existing wire traffic to non-declaring providers is unchanged.

## 0.16.0

- Raise dependency floors for the resource-accounting wire release; the public dependency types require a breaking minor version.

## 0.15.0

- Breaking: upgrade public frame and decoding types to protocol 0.34. Upgrade transport and protocol together so consumers do not mix incompatible Rust types. Handshake, connection-file and frame-envelope encodings are unchanged.

## 0.14.1

- Additive. The connection file may carry an optional `local_endpoint` key naming the daemon's same-user local listener: `{"kind":"unix","path":"…"}` or `{"kind":"pipe","name":"…"}`. New `LocalEndpoint` type; `read_with_local_endpoint` and `read_for_client_with_local_endpoint` return it beside `ConnectionInfo` from the same owner-checked read (absent key is `None`, a malformed one is an error); `write_atomic_with_local_endpoint` writes it, and with `None` writes bytes identical to `write_atomic`. `ConnectionInfo` and its fields are unchanged, and `read`/`read_for_client` still parse files with or without the key.

## 0.14.0

- **Breaking dependency upgrade.** Re-export subc-protocol 0.33, whose `ToolCallRequest` gains the optional `output_refs` member (breaking for struct literals). A consumer that also depends on subc-protocol directly must move both together. No other change.

## 0.13.0

- **Breaking dependency upgrade.** Re-export subc-protocol 0.32; scope selectors now use a constructor and an optional bind-proof builder.

## 0.12.0

- **Breaking.** Requires `subc-protocol` 0.31. `read_frame`, `write_frame` and `FrameIoError::DecodeHeader` expose protocol types: consumers must upgrade transport and protocol together. Replace `ScopeStamp` literals with its constructor and setters and account for optional `call_mode` in raw bind constructors and exhaustive patterns. Transport framing and authentication are unchanged.

## 0.11.1

- Protect Windows connection-file temporaries with an explicit owner-only DACL at creation. Verify the opened file's owner and DACL before reading, refusing foreign owners, broad grants, null DACLs and unsupported ACE types as `ConnectionFileError::Invalid`. Create missing publication directories privately and refuse existing shared publication directories without changing their ACLs.

## 0.11.0

- **Breaking.** Requires `subc-protocol` 0.30. `read_frame`, `write_frame` and `FrameIoError::DecodeHeader` expose `subc-protocol` types, so their types change with it. No behaviour change.

## 0.10.1

- Test-only: the tests' helpers (temporary directories, process-liveness checks, and copies of test programs under `ckdev-` names) now come from the published `cortexkit-test-support` crate, which other CortexKit repositories also use, instead of a private copy in this repository. No runtime change.

## 0.10.0

- Takes subc-protocol 0.29.0: `ToolCallRequest.preset` and `ScopeAttributes.flow_id` are optional wire fields, but this release is breaking for Rust struct literals. Update protocol and transport dependencies together to avoid incompatible public protocol types.

## 0.9.1

- Validate public frames before writing any bytes, including the body-size cap and all header decode rules.
- Refuse Unix connection-file ancestors owned by users other than the effective user or root, even when their mode is not group/world writable.
- Read Unix connection files only when owned by the effective user, checking metadata on the same opened file that supplies the key.

## 0.9.0 — 2026-10-01

- Minor bump because this crate's public types come from `subc-protocol`, which moves to 0.28.0 (its `ToolCallRequest` gains an `origin` field; see that crate's changelog). A consumer that also depends on `subc-protocol` directly must move both together, or two incompatible copies of the protocol types would meet. No other change.
