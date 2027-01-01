# Changelog

## 0.5.40

- Built with cortexkit-doctor 0.7.11.

## 0.5.39

- Built with cortexkit-doctor 0.7.8.

## 0.5.38

- Built with cortexkit-doctor 0.7.7.

## 0.5.37

- No change in behaviour: its dependencies are newer.

## 0.5.36

- Built with cortexkit-doctor 0.7.4. Nothing else changes.

## 0.5.35

- Built with cortexkit-doctor 0.7.0. Nothing else changes.

## 0.5.32

- No change in behaviour: its dependencies are newer.

## 0.5.31

- No change in behaviour: its dependencies are newer.

## 0.5.30

- The manifest says that this module runs no code of others (`hosts_third_party_code: false`). A CortexKit release of it is now recognised as such, as the other modules are.

## 0.5.29

- Process inspection refusals now say "the service" instead of "the daemon" when they mean the CortexKit service.


- `ck doctor` tells you when Process Inspector's system profiler is missing.

## 0.5.27

- Build against the control and client 0.52 release lines.

## 0.5.26

- Build against the control and client 0.51 release lines.

## 0.5.25

- Use the client and control releases that support confirmation before approving a request from another computer.

## 0.5.24

- On Windows, store data under `%LOCALAPPDATA%\cortexkit`, like the daemon (cortexkit-store-types 0.2.3). Before this it went under `%APPDATA%` (Roaming), so files the daemon or setup pointed at in `AppData\Local` weren't there.

## 0.5.23

- Use the client, control, and protocol versions that support daemon safety levels.

## 0.5.22

- Build against subc-control and subc-client-rs 0.48.

## 0.5.21

- Declare `ck-inspect` as the module's own name alongside `Process Inspector`.

## 0.5.20

- Declare the `activity` icon for Process Inspector.

## 0.5.19

- Declare the `Process Inspector` display name in the inspect HELLO manifest.

## 0.5.18

- Use `subc-client-rs` 0.47.0, which requires the re-released transport.

## 0.5.17

- Update workspace dependencies for the new protocol and control wire releases.

## 0.5.16

- Update workspace dependencies for the new protocol and control wire releases.

## 0.5.15

- Require subc-client-rs 0.45.0.

## 0.5.14

- Require subc-control 0.45.0 and subc-client-rs 0.44.5.

## 0.5.13

- Require subc-control 0.44.0 and subc-client-rs 0.44.4.

## 0.5.12

- Require subc-client-rs 0.44.0.

## 0.5.11

- Require subc-client-rs 0.43.0.

## 0.5.10

- Raise the dependency floors for the accepting-drain release.

## 0.5.9

- Declare that Process inspection has no settings in the desktop Settings list.

## 0.5.8

- Include the daemon's own process counters in `module.resources` as `subc`,
  marked with `kind: "daemon"`. The row appears when the daemon reports its
  first resource reading.
- Accept `subc` in `module.profile` with the same limits as supervised modules.
  Profiling requires the daemon to report its PID; the OS may refuse attachment
  to a hardened daemon on macOS.

## 0.5.7

- Support supervised registration over the daemon's registration channel. Queries
  received while the roster connection starts return `roster_unavailable` with a
  retry hint.

## 0.5.6

- Require subc-client-rs 0.41.2 and subc-control 0.42.0 for the settings release.

## 0.5.5

- Require Rust client 0.41.0 for the public registration-channel adoption API.
- Raise subc-control to 0.41 for scope lifecycle watches, with matching minimum dependency versions for the Rust SDK and sibling crates; no direct behavior changes.

## 0.5.4

- Raise the Rust client requirement to 0.40.2 for process-local module re-exports.

## 0.5.3

- Raise the Rust client requirement to 0.40.1 for additive module control hooks.

## 0.5.2

- Dependency-only upgrade to client/control 0.40; the public manifest and serve
  API exposes neither dependency's types, and inspection behavior is unchanged.

## 0.5.1

- Refuse profiles when one-minute host load exceeds twice the logical CPU count,
  without spending the module cooldown; unreadable load fails open.

## 0.5.0

- Adopt client/control 0.39 and protocol 0.37. The public `manifest()`
  returns the new protocol type, so downstream callers must upgrade their
  protocol dependency together. The manifest gains optional private-registration
  and provider-declaration fields; inspection behavior is unchanged.

## 0.4.4

- Tests only: write test scripts through a `sh` child instead of `std::fs::write`, so a
  thread forking for another test can't hold a writable descriptor on a script being
  launched (Linux `ETXTBSY`, seen as "cannot start sampler" in CI), and publish the
  symbolizer fixture's pid with a rename so the test never reads an empty file.

## 0.4.3

- Require subc-client-rs 0.38.0 for scoped managed calls and watches. This dependency-only patch keeps wire behavior unchanged.

## 0.4.2

- Refresh control and Rust-client requirements for the extensible supervisor resource API; inspection behavior is unchanged.

## 0.4.1

- Add optional per-image macOS profile `symbolization` outcomes with distinct-frame counts and fixed failure reasons. Preserve offset frames and successful profiles on symbolization failures; distinguish an exhausted deadline before launch from a killed symbolizer in info-level stderr diagnostics without debug-file paths or stacks.
- Include symbolization outcomes in the existing 16 KiB reply budget, truncating them last. The reply field is additive and optional: readers must ignore unknown object members. Existing typed replies accept absent outcomes and unknown members; Linux replies are unchanged.

## 0.4.0

- Adopt the coordinated protocol 0.36 scope-type dependency family. **Rust migration:** add a wildcard arm to any `ScopeKind` match; `ScopeKind` is now non-exhaustive and includes `Federated`. Existing wire traffic to non-declaring providers is unchanged.

## 0.3.0

- Raise dependency floors for the resource-accounting wire release; the public dependency types require a breaking minor version.

## 0.2.1

- Adopt compatible dependency requirements for the updated route-open control types; no behavior change.

## 0.2.0

- Breaking: `manifest()` now returns the protocol 0.34 `ModuleManifest`; the internal module handler uses Rust client 0.33. Test openers use project-free identities. Inspection admission remains based on the daemon-stamped principal or an owner-authorized flow scope, not a caller-supplied folder.

## 0.1.6

- Name stripped macOS profile frames using a module's UUID-indexed dSYM bundles. Symbolization shares the sampling deadline, is bounded to 256 addresses per image, and preserves image offsets when symbols are unavailable. Merge named stacks before ranking and applying reply limits.
- Treat blocking socket reads, accepts, connects, select/pselect, and waitid calls as idle leaves so blocked threads do not outrank running code.

## 0.1.5

- macOS profiles rank threads by `busy_samples`, the samples whose leaf frame was not a known wait, and list only those running stacks. `sample` samples every thread at every tick, so 0.1.4 ranked by equal totals and then by name, and idle threads filled the eight-thread and 16 KiB limits before the busy ones.
- More kernel waits count as idle: mutex and `__ulock` waits, `kevent64`, `mach_msg2_trap`, semaphore traps, blocking `read`, `select`, `poll`, `sigsuspend` and `wait4`.
- A frame in a stripped binary is reported as `image+0xOFFSET` instead of `???`, so its owner can symbolize it against that build's debug symbols.

## 0.1.4

- Wrap successful replies in the standard management envelope, `{"result": <value>}`. 0.1.3 returned the bare value, which management callers such as flows through Basal refuse as unreadable. Refusals still go out as Error frames. The profile is trimmed so the whole reply, envelope included, stays within 16 KiB.

## 0.1.3

- Read requests in the fleet's management envelope, `{"method": "<operation>", "params": {...}}`, which flows through Basal, the phone and other management callers send. 0.1.2 and earlier expected `{"op": ...}` with fields at the top level, so every routed caller except `ck` was refused. `params` may be omitted for `module.resources`. `ck module resources` and `ck module profile` now send the same envelope.

## 0.1.2

- `module.profile` accepts `seconds` sent as a whole-valued float such as `8.0`, which callers in JavaScript (flows through Basal) can send for 8. Fractions, strings and values outside 1 to 10 are still refused.
- A refused request now names what was wrong: missing `op`, an unknown op, an unexpected field, `module_id` not a string, or `seconds` out of range. The reasons are fixed text and never echo the caller's input.

## 0.1.1

- A profile no longer reports `truncated: true` because an idle thread's deep wait stack was cut. Idle threads are dropped from the reply whole, so cutting their stacks removes nothing the reply would have shown. `truncated` now means a reported thread, stack or frame list was shortened.

## 0.1.0

- Add routed, read-only `module.resources` and bounded `module.profile` queries for
  direct operators and owner-authorized flows. Profiles summarize macOS stacks or
  Linux thread CPU, with process-generation checks and terminal refusals.
