# ck-nats-engine

> [!WARNING]
> **Alpha.** ck-nats-engine is in early development and is not yet released for general use.
> Breaking changes will happen between versions, including changes to its settings,
> stored data and interfaces. Pin an exact version if you depend on it.

Since version 0.1.3, every leaf link starts with TLS, before any NATS `INFO` is sent.
Both ends must support TLS-first. The hub's TLS 1.3 listener asks `ck-nats-server`
to sign handshakes with Ed25519 over the engine's stdin/stdout channel.
The hub waits for its first listener state before opening the server, and a
listener port or certificate change requires a restart. Version 0.1.1 added
`ck-nats-engine --version`, which prints the build version
without reading configuration or opening the store.

The private child of `ck-nats-server`. It reads the existing NATS configuration
and owns the embedded server. Standard input and output are exclusively the v1
newline-delimited JSON channel; server logs go to standard error. Closing stdin
shuts down the server and exits within five seconds.

## Build and test

Install Go 1.26.4 and `patch`, then run from the repository root. A build for Windows
also needs the repository's Rust toolchain: `program-info` writes the
name, version and icon that Windows shows for the program.

```sh
bash scripts/build-nats-engine.sh
GOOS=linux GOARCH=amd64 bash scripts/build-nats-engine.sh
GOOS=linux GOARCH=arm64 bash scripts/build-nats-engine.sh
GOOS=darwin GOARCH=arm64 bash scripts/build-nats-engine.sh
GOOS=windows GOARCH=amd64 bash scripts/build-nats-engine.sh
GOOS=windows GOARCH=arm64 bash scripts/build-nats-engine.sh
bash scripts/build-nats-engine.sh --test -v -run 'Test(Codec|Signer|Remote|Engine)'
```

Core's `x64` architecture is Go's `amd64`. The default output is
`target/nats-engine/GOOS-GOARCH/ck-nats-engine` (`.exe` on Windows); an optional
first argument overrides the output path. Run the binary with `-c server.conf`.
Cross-builds are static (`CGO_ENABLED=0`); signing and distribution are separate.

The script downloads the committed module graph, verifies its checksums, copies
the pinned upstream module into a temporary build directory, applies
the six `.patch` files beside this one with zero fuzz, and builds through a temporary module
replacement. It never modifies the module cache or commits upstream source.
Tests must use the same script so they exercise the carried patches.
Release hosts without the pinned Go version can run
`bash scripts/go-toolchain.sh bash scripts/build-nats-engine.sh` (or append
`--test` and the test filter). The helper downloads the official toolchain into
`target/`, verifies a pinned SHA-256, and changes `PATH` only for that command.

`reload-signaturecb.patch` only excludes `SignatureCB` from remote reload equality: Go callbacks
cannot be compared with `reflect.DeepEqual`, even when they are unchanged.
Remote names are mapped to synthetic `Nkey` identities (`ck-bus:<name>`), never
to credentials files. The callback takes precedence over upstream seed handling.
Changing the account, deny lists or pin requires a new name; renaming removes the
old remote and adds the new one. Peer pins authenticate the leaf SPKI directly;
hosted pins trust only the presented pinned CA and require a valid chain and DNS
name.

`consumer-flush.patch` writes each reader's position to disk at most once a second,
instead of ten times. NATS replaces a whole file for each write, which was nearly
everything the server wrote. A stop writes every position. After a crash of the
server, a reader gets the messages it confirmed in the last second again, instead
of those of the last tenth of a second. NATS doesn't force positions to the disk, so
after a power cut the operating system's own delay comes on top, as before.

`recovery-progress.patch` counts the message blocks that NATS reads from the disk. After
an unclean end NATS reads the whole store again before it opens its port. While that count
grows, the engine waits without a limit and sends the wrapper a `starting` frame with it
once a second. A start in which no block was read for a minute ends the engine.

`source-retry.patch` brings the hub's messages in as soon as the link is back. NATS asks
the sources of a stream again when a link comes up, but not while it waits for the answer
to an earlier request, up to 30 seconds. A request sent while the link was down never gets
one, so with the patch the new link ends that wait. The patch also lowers the longest wait
after a failed request from two minutes to ten seconds.

`consumer-name.patch` refuses a request that makes a reader on the subject without a name
(`$JS.API.CONSUMER.CREATE.<stream>`) but names one in its body. NATS takes that name and
changes a reader that already has it. A permission sees only the subject, so a computer
that may make unnamed readers on a stream it shares could have ended or paused another
computer's. NATS' own readers for a stream's sources keep working: a stream marks its request as
one for a source, and the server gives such a reader a new name of its own.

`sync-writes.patch` puts messages on the disk itself within a second. NATS confirms a
message once the operating system has it, and asks for the disk only every two minutes, so a
power cut could take back two minutes of confirmed messages. After it the server gave their
numbers to other messages, and a reader that remembered such a number waited for good. On a
hub that isn't enough, because other computers act on what it confirms: with `--hub` the
engine sets NATS' own `SyncAlways`, and every message is on the disk before it is confirmed.

Once a second the engine looks at its status. When more than 30 seconds of the wall clock
lie between two looks, the computer slept, and the engine closes its links to hubs so that
NATS dials them again. Setting the clock forward by that much does the same.

With `--hub`, the engine waits for `state.hub_listener` before starting NATS.
It does not read `server.conf` while idle: ck-bus writes that file during hub
setup. A missing or invalid file after a listener arrives produces `apply_failed`
and leaves the engine waiting for another state.
The leaf listener uses only TLS 1.3 and the supplied public Ed25519 certificate;
each handshake signs through `tls_sign` on the private channel, with a five-second
budget. Later states can retain the listener but cannot replace its port or
certificate. Without `--hub`, a listener state is refused.
